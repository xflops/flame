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

use std::collections::HashSet;

use ::rpc::flame::v1::{
    self as rpc, frontend_server::Frontend, DeleteNodeRequest, GetNodeRequest,
    ListApplicationsRequest, ListExecutorsRequest, ListNodesRequest, ListSessionsRequest,
    ResumeSessionRequest, SuspendSessionRequest, Task, WatchTaskRequest,
};
use common::apis::{self, ApplicationAttributes, ResourceRequirement, SessionAttributes};
use futures::{Stream, StreamExt};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Status};

use super::super::frontend::{resolve_session_resreq, DEFAULT_FALLBACK_RESREQ};
use super::super::Flame;

async fn watch_task_stream<S>(
    controller: crate::controller::ControllerPtr,
    watch_requests: S,
    tx: mpsc::Sender<Result<Task, Status>>,
) -> Result<(), Status>
where
    S: Stream<Item = Result<WatchTaskRequest, Status>> + Unpin + Send + 'static,
{
    let flame = Flame {
        controller: controller.clone(),
        cluster_default_resreq: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| Status::internal(error.to_string()))?;
    let address = listener.local_addr().unwrap();
    let incoming = futures::stream::unfold(listener, |listener| async move {
        let (socket, _) = listener.accept().await.ok()?;
        Some((Ok::<_, std::io::Error>(socket), listener))
    });
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(rpc::frontend_server::FrontendServer::new(flame))
            .serve_with_incoming(Box::pin(incoming)),
    );
    let result = async {
            let endpoint = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
                .map_err(|error| Status::internal(error.to_string()))?;
            let channel = endpoint
                .connect()
                .await
                .map_err(|error| Status::internal(error.to_string()))?;
            let mut client = rpc::frontend_client::FrontendClient::new(channel);
            let response = tokio::select! {
                _ = tx.closed() => return Ok(()),
                response = client.watch_tasks(watch_requests.map(|watch_request| watch_request.unwrap())) => response?,
            };
            let mut task_updates = response.into_inner();
            loop {
                tokio::select! {
                    _ = tx.closed() => return Ok(()),
                    task_update = task_updates.message() => match task_update? {
                        Some(task_update) => tx.send(Ok(task_update)).await
                            .map_err(|_| Status::cancelled("task watch stream closed"))?,
                        None => return Ok(()),
                    },
                }
            }
        }
        .await;
    server.abort();
    result
}

async fn watch_test_storage_and_controller() -> (
    crate::storage::StoragePtr,
    crate::controller::ControllerPtr,
    apis::SessionID,
) {
    task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await
}

async fn task_test_controller(
    storage_url: String,
) -> (
    crate::storage::StoragePtr,
    crate::controller::ControllerPtr,
    apis::SessionID,
) {
    task_test_controller_with_recovery(storage_url, true).await
}

async fn task_test_controller_with_recovery(
    storage_url: String,
    recoverable: bool,
) -> (
    crate::storage::StoragePtr,
    crate::controller::ControllerPtr,
    apis::SessionID,
) {
    let config = common::ctx::FlameClusterContext {
        cluster: common::ctx::FlameCluster {
            storage: storage_url,
            ..Default::default()
        },
        ..Default::default()
    };
    let storage = crate::storage::new_ptr(&config).await.unwrap();
    let controller = crate::controller::new_ptr(storage.clone());
    controller
        .register_application("test-app".to_string(), ApplicationAttributes::default())
        .await
        .unwrap();
    // File-backed event managers share a root; isolate each fixture's session files.
    let ssn_id = format!("watch-test-session-{}", uuid::Uuid::new_v4());
    controller
        .create_session(SessionAttributes {
            recoverable,
            id: ssn_id.clone(),
            application: "test-app".to_string(),
            resreq: Some(ResourceRequirement {
                cpu: 1,
                memory: 1024,
                gpu: 0,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    (storage, controller, ssn_id)
}

async fn watch_test_controller() -> (crate::controller::ControllerPtr, apis::SessionID) {
    let (_, controller, ssn_id) = watch_test_storage_and_controller().await;
    (controller, ssn_id)
}

fn watch_request(ssn_id: &str, task_id: apis::TaskID) -> WatchTaskRequest {
    WatchTaskRequest {
        session_id: ssn_id.to_string(),
        task_id: task_id.to_string(),
    }
}

type WatchRequest = Result<WatchTaskRequest, Status>;

fn watch_requests(
    ssn_id: &str,
    task_id: apis::TaskID,
) -> (mpsc::Sender<WatchRequest>, ReceiverStream<WatchRequest>) {
    let (tx, rx) = mpsc::channel(1);
    tx.try_send(Ok(watch_request(ssn_id, task_id))).unwrap();
    (tx, ReceiverStream::new(rx))
}

fn test_flame(controller: crate::controller::ControllerPtr) -> Flame {
    Flame {
        controller,
        cluster_default_resreq: None,
    }
}

fn rr(cpu: u64, memory: u64, gpu: i32) -> ResourceRequirement {
    ResourceRequirement { cpu, memory, gpu }
}

#[tokio::test]
async fn unary_lists_return_the_default_limited_collection() {
    let (_, controller, _) = task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await;
    let flame = Flame {
        controller: controller.clone(),
        cluster_default_resreq: None,
    };
    let sessions = Frontend::list_sessions(&flame, Request::new(ListSessionsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(sessions.sessions.len(), 1);
    let nodes = Frontend::list_nodes(&flame, Request::new(ListNodesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let executors = Frontend::list_executors(&flame, Request::new(ListExecutorsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(nodes.nodes.is_empty());
    assert!(executors.executors.is_empty());
    let apps = Frontend::list_applications(
        &flame,
        Request::new(ListApplicationsRequest {
            state: None,
            paging: None,
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(apps.applications.len(), 1);
    assert_eq!(
        apps.applications[0]
            .metadata
            .as_ref()
            .map(|metadata| metadata.name.as_str()),
        Some("test-app")
    );
}

#[tokio::test]
async fn none_finished_task_remains_readable_from_get_and_watch() {
    let (storage, controller, ssn_id) = task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await;
    let task = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    storage
        .update_task_result(
            storage.get_session_ptr(ssn_id.clone()).await.unwrap(),
            storage.get_task_ptr(task.gid()).await.unwrap(),
            apis::TaskResult {
                state: apis::TaskState::Succeed,
                output: Some(bytes::Bytes::from_static(b"retained result")),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(storage.get_task_ptr(task.gid()).await.is_err());
    let history = controller.get_task(ssn_id.clone(), task.id).await.unwrap();
    assert_eq!(history.state, apis::TaskState::Succeed);
    assert_eq!(
        history.output,
        Some(bytes::Bytes::from_static(b"retained result"))
    );
    assert!(!history.events.is_empty());
    let session = controller.get_session(ssn_id.clone()).await.unwrap();
    assert_eq!(session.task_counts.succeed, 1);
    assert!(session.tasks.is_empty());

    let (requests_tx, requests) = watch_requests(&ssn_id, task.id);
    let (tx, mut rx) = mpsc::channel(1);
    let watcher = tokio::spawn(watch_task_stream(controller, requests, tx));
    let reported = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        reported.spec.unwrap().output.as_deref(),
        Some(b"retained result".as_slice())
    );
    let status = reported.status.unwrap();
    assert_eq!(status.state, rpc::TaskState::Succeed as i32);
    assert_eq!(status.events.len(), history.events.len());
    {
        let _requests_tx = requests_tx;
    }
    watcher.await.unwrap().unwrap();
}

#[tokio::test]
async fn late_watch_reads_evicted_terminal_result_and_events() {
    use common::apis::{TaskResult, TaskState};

    for recoverable in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("fs://{}", dir.path().join("data").display());
        let (storage, controller, ssn_id) =
            task_test_controller_with_recovery(url, recoverable).await;
        let task = controller
            .create_task(ssn_id.clone(), None, None)
            .await
            .unwrap();
        storage
            .update_task_result(
                storage.get_session_ptr(ssn_id.clone()).await.unwrap(),
                storage.get_task_ptr(task.gid()).await.unwrap(),
                TaskResult {
                    state: TaskState::Failed,
                    message: Some("persisted failure".into()),
                    output: Some(bytes::Bytes::from_static(b"failure output")),
                },
            )
            .await
            .unwrap();
        assert!(storage.get_task_ptr(task.gid()).await.is_err());
        let (requests_tx, requests) = watch_requests(&ssn_id, task.id);
        let (tx, mut rx) = mpsc::channel(1);
        let watcher = tokio::spawn(watch_task_stream(controller, requests, tx));
        let reported = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            reported.spec.unwrap().output.as_deref(),
            Some(b"failure output".as_slice())
        );
        let status = reported.status.unwrap();
        assert_eq!(status.state, rpc::TaskState::Failed as i32);
        assert!(status
            .events
            .iter()
            .any(|event| event.message.as_deref() == Some("Task <1> failed. persisted failure")));
        // Ending registrations lets the stream finish after the terminal response.
        {
            let _requests_tx = requests_tx;
        }
        watcher.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn watch_tasks_omits_event_history_until_terminal_state() {
    let (controller, ssn_id) = watch_test_controller().await;
    let task = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    assert!(!controller
        .get_task(ssn_id.clone(), task.id)
        .await
        .unwrap()
        .events
        .is_empty());

    let (_requests_tx, requests) = watch_requests(&ssn_id, task.id);
    let (tx, mut rx) = mpsc::channel(1);
    let watcher = tokio::spawn(watch_task_stream(controller, requests, tx));
    let reported = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let status = reported.status.unwrap();
    assert_eq!(status.state, rpc::TaskState::Pending as i32);
    assert!(status.events.is_empty());
    drop(rx);
    watcher.await.unwrap().unwrap();
}

#[tokio::test]
async fn watch_tasks_includes_failed_task_event_message() {
    use common::apis::{TaskGID, TaskResult, TaskState};

    let (storage, controller, ssn_id) = watch_test_storage_and_controller().await;
    let task = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    let ssn_ptr = storage.get_session_ptr(ssn_id.clone()).await.unwrap();
    let task_ptr = storage
        .get_task_ptr(TaskGID {
            ssn_id: ssn_id.clone(),
            task_id: task.id,
        })
        .await
        .unwrap();
    storage
        .update_task_result(
            ssn_ptr,
            task_ptr,
            TaskResult {
                state: TaskState::Failed,
                message: Some("task failed on worker".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let (_requests_tx, requests) = watch_requests(&ssn_id, task.id);
    let (tx, mut rx) = mpsc::channel(1);
    let watcher = tokio::spawn(watch_task_stream(controller, requests, tx));
    let reported = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let status = reported.status.unwrap();
    assert_eq!(status.state, rpc::TaskState::Failed as i32);
    assert!(status.events.iter().any(|event| {
        event.message.as_deref() == Some("Task <1> failed. task failed on worker")
    }));
    drop(rx);
    watcher.await.unwrap().unwrap();
}

#[tokio::test]
async fn watch_tasks_rejects_unknown_task() {
    let (controller, ssn_id) = watch_test_controller().await;
    let (_requests_tx, requests) = watch_requests(&ssn_id, 999);
    let (tx, _rx) = mpsc::channel(1);
    let result = watch_task_stream(controller, requests, tx).await;
    assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
}

#[tokio::test]
async fn watch_tasks_rejects_empty_registration_stream() {
    let (controller, _ssn_id) = watch_test_controller().await;
    let (_requests_tx, requests_rx) = mpsc::channel::<Result<WatchTaskRequest, Status>>(1);
    drop(_requests_tx);
    let (tx, _rx) = mpsc::channel(1);
    let result = watch_task_stream(controller, ReceiverStream::new(requests_rx), tx).await;
    assert_eq!(result.unwrap_err().code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn delete_node_rpc_removes_stale_nodes_and_reports_rejections() {
    let (storage, controller, session_id) = task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await;
    let flame = test_flame(controller.clone());
    for (name, state) in [
        ("old-worker", apis::NodeState::NotReady),
        ("ready-worker", apis::NodeState::Ready),
        ("occupied-worker", apis::NodeState::Ready),
    ] {
        storage
            .register_node(&apis::Node {
                name: name.into(),
                state,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    controller
        .create_executor("occupied-worker".into(), session_id)
        .await
        .unwrap();
    storage
        .update_node_state("occupied-worker", apis::NodeState::Unknown)
        .await
        .unwrap();
    for (name, code) in [
        ("", tonic::Code::InvalidArgument),
        ("missing-worker", tonic::Code::NotFound),
        ("ready-worker", tonic::Code::InvalidArgument),
        ("occupied-worker", tonic::Code::InvalidArgument),
    ] {
        let error = Frontend::delete_node(
            &flame,
            Request::new(DeleteNodeRequest { name: name.into() }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), code);
    }
    let result = Frontend::delete_node(
        &flame,
        Request::new(DeleteNodeRequest {
            name: "old-worker".into(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(result.return_code, 0);
    let listed = Frontend::list_nodes(&flame, Request::new(ListNodesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.nodes.len(), 2);
    let error = Frontend::get_node(
        &flame,
        Request::new(GetNodeRequest {
            name: "old-worker".into(),
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
}

#[tokio::test]
async fn suspend_and_resume_session_round_trip() {
    let (controller, session_id) = watch_test_controller().await;
    let flame = test_flame(controller);

    let suspended = flame
        .suspend_session(Request::new(SuspendSessionRequest {
            session_id: session_id.clone(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        suspended.status.unwrap().state,
        rpc::SessionState::Suspending as i32
    );
    // No executor serves the session, so the scheduler completes the suspend.
    flame
        .controller
        .suspend_session(session_id.clone())
        .await
        .unwrap();

    let resumed = flame
        .resume_session(Request::new(ResumeSessionRequest { session_id }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        resumed.status.unwrap().state,
        rpc::SessionState::Open as i32
    );
}

#[tokio::test]
async fn suspend_session_maps_errors() {
    let (controller, session_id) = watch_test_controller().await;
    let flame = test_flame(controller);

    let status = flame
        .suspend_session(Request::new(SuspendSessionRequest {
            session_id: "missing".to_string(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::NotFound);

    flame
        .controller
        .close_session(session_id.clone())
        .await
        .unwrap();
    assert!(flame
        .suspend_session(Request::new(SuspendSessionRequest { session_id }))
        .await
        .is_err());
}

#[tokio::test]
async fn watch_tasks_rejects_registration_after_session_close() {
    let (controller, ssn_id) = watch_test_controller().await;
    let task = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    controller.close_session(ssn_id.clone()).await.unwrap();

    let (_requests_tx, requests) = watch_requests(&ssn_id, task.id);
    let (tx, _rx) = mpsc::channel(1);
    let result = watch_task_stream(controller, requests, tx).await;
    let status = result.unwrap_err();
    assert_eq!(status.code(), tonic::Code::NotFound);
    assert_eq!(status.message(), "session is closed");
}

#[tokio::test]
async fn suspension_closes_watches_in_both_recovery_modes() {
    for recoverable in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("fs://{}", dir.path().join("data").display());
        let (_, controller, id) = task_test_controller_with_recovery(url, recoverable).await;
        controller
            .signal_session(id.clone(), apis::Signal::Suspend)
            .await
            .unwrap();
        let old = controller
            .create_task(id.clone(), None, None)
            .await
            .unwrap();
        let (_requests_tx, requests) = watch_requests(&id, old.id);
        let (tx, mut rx) = mpsc::channel(2);
        let watcher = tokio::spawn(watch_task_stream(controller.clone(), requests, tx));
        rx.recv().await.unwrap().unwrap();

        controller.suspend_session(id.clone()).await.unwrap();
        let fresh = controller.create_task(id, None, None).await.unwrap();
        assert_eq!(fresh.id == old.id, !recoverable);
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
        assert!(rx.try_recv().is_err(), "suspension must not replay tasks");
    }
}

#[tokio::test]
async fn watch_tasks_reports_terminal_state_then_closes_on_session_close() {
    let (controller, ssn_id) = watch_test_controller().await;
    let task = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    let (_requests_tx, requests) = watch_requests(&ssn_id, task.id);
    let (tx, mut rx) = mpsc::channel(2);
    let watcher = tokio::spawn(watch_task_stream(controller.clone(), requests, tx));
    rx.recv().await.unwrap().unwrap();

    controller.close_session(ssn_id.clone()).await.unwrap();
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        terminal.status.unwrap().state,
        rpc::TaskState::Cancelled as i32
    );
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), watcher)
        .await
        .unwrap()
        .unwrap();
    let status = result.unwrap_err();
    assert_eq!(status.code(), tonic::Code::NotFound);
    assert_eq!(status.message(), "session task watch closed");
}

#[tokio::test]
async fn watch_tasks_reports_only_registered_ids_on_one_stream() {
    let (controller, ssn_id) = watch_test_controller().await;
    let first = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    let second = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    let _unregistered = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();

    let (requests_tx, requests) = watch_requests(&ssn_id, first.id);
    let (tx, mut rx) = mpsc::channel(2);
    let watcher = tokio::spawn(watch_task_stream(controller.clone(), requests, tx));
    let initial = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(initial.metadata.unwrap().id, first.id.to_string());
    assert_eq!(
        initial.status.unwrap().state,
        rpc::TaskState::Pending as i32
    );
    // The second task exists in the session but has not been registered.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
            .await
            .is_err()
    );

    requests_tx
        .send(Ok(watch_request(&ssn_id, first.id)))
        .await
        .unwrap();
    let repeated_snapshot = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(repeated_snapshot.metadata.unwrap().id, first.id.to_string());
    assert_eq!(
        repeated_snapshot.status.unwrap().state,
        rpc::TaskState::Pending as i32
    );

    requests_tx
        .send(Ok(watch_request(&ssn_id, second.id)))
        .await
        .unwrap();
    drop(requests_tx);
    let second_initial = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(second_initial.metadata.unwrap().id, second.id.to_string());
    assert_eq!(
        second_initial.status.unwrap().state,
        rpc::TaskState::Pending as i32
    );

    controller.close_session(ssn_id.clone()).await.unwrap();
    let mut completed = HashSet::new();
    for _ in 0..2 {
        let reported = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            reported.status.unwrap().state,
            rpc::TaskState::Cancelled as i32
        );
        completed.insert(reported.metadata.unwrap().id);
    }
    assert_eq!(
        completed,
        HashSet::from([first.id.to_string(), second.id.to_string()])
    );
    let status = watcher.await.unwrap().unwrap_err();
    assert_eq!(status.code(), tonic::Code::NotFound);
    assert_eq!(status.message(), "session task watch closed");
}

#[tokio::test]
async fn watch_tasks_stops_when_response_stream_is_dropped() {
    let (controller, ssn_id) = watch_test_controller().await;
    let task = controller
        .create_task(ssn_id.clone(), None, None)
        .await
        .unwrap();
    let (_requests_tx, requests) = watch_requests(&ssn_id, task.id);
    let (tx, rx) = mpsc::channel(1);
    let watcher = tokio::spawn(watch_task_stream(controller, requests, tx));
    tokio::task::yield_now().await;
    drop(rx);
    tokio::time::timeout(std::time::Duration::from_secs(1), watcher)
        .await
        .expect("watch must stop after response stream closes")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn watch_tasks_stops_before_first_request_when_response_stream_is_dropped() {
    let (controller, _ssn_id) = watch_test_controller().await;
    let (_requests_tx, requests_rx) = mpsc::channel::<Result<WatchTaskRequest, Status>>(1);
    let (tx, rx) = mpsc::channel(1);
    let watcher = tokio::spawn(watch_task_stream(
        controller,
        ReceiverStream::new(requests_rx),
        tx,
    ));
    drop(rx);
    tokio::time::timeout(std::time::Duration::from_secs(1), watcher)
        .await
        .expect("watch must stop before its first request when response stream closes")
        .unwrap()
        .unwrap();
}

#[test]
fn explicit_resreq_returned_verbatim() {
    let explicit = rr(2, 2 * 1024 * 1024 * 1024, 1);
    let cluster_default = Some(rr(4, 8 * 1024 * 1024 * 1024, 0));
    let res = resolve_session_resreq(Some(explicit.clone()), cluster_default.as_ref());
    assert_eq!(
        res, explicit,
        "explicit resreq must be returned verbatim and override the cluster default"
    );
}

#[test]
fn cluster_default_used_when_explicit_unset() {
    let cluster_default = rr(4, 8 * 1024 * 1024 * 1024, 2);
    let res = resolve_session_resreq(None, Some(&cluster_default));
    assert_eq!(
        res, cluster_default,
        "should clone the cluster default when no explicit resreq is supplied"
    );
}

#[test]
fn hardcoded_fallback_when_no_cluster_default() {
    let res = resolve_session_resreq(None, None);
    assert_eq!(
        res, DEFAULT_FALLBACK_RESREQ,
        "should yield the hardcoded fallback (cpu=1, mem=1GiB, gpu=0)"
    );
}

/// Record-count pages never aggregate task execution payloads onto the wire.
#[tokio::test]
async fn task_pages_return_metadata_while_get_keeps_large_inputs() {
    use prost::Message;
    let (_, controller, id) = task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await;
    let mut tasks = Vec::new();
    for _ in 0..5 {
        tasks.push(
            controller
                .create_task(id.clone(), Some(bytes::Bytes::from(vec![7; 900_000])), None)
                .await
                .unwrap(),
        );
    }
    let flame = test_flame(controller);
    let page = Frontend::list_tasks(
        &flame,
        Request::new(rpc::ListTasksRequest {
            session_id: id.clone(),
            paging: Some(rpc::Paging {
                limit: 5,
                number: 1,
                total: Some(999),
            }),
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(page.paging.unwrap().total, Some(5));
    assert_eq!(page.tasks.len(), 5);
    assert!(page.encoded_len() < 10_000);
    for task in page.tasks {
        let spec = task.spec.unwrap();
        assert!(spec.input.is_none() && spec.output.is_none() && spec.affinity.is_empty());
        assert!(task.status.unwrap().events.is_empty());
    }
    let second_page = Frontend::list_tasks(
        &flame,
        Request::new(rpc::ListTasksRequest {
            session_id: id.clone(),
            paging: Some(rpc::Paging {
                limit: 2,
                number: 2,
                total: None,
            }),
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(second_page.paging.unwrap().total, Some(5));
    assert_eq!(
        second_page
            .tasks
            .iter()
            .map(|task| task.metadata.as_ref().unwrap().id.as_str())
            .collect::<Vec<_>>(),
        ["3", "2"]
    );
    let full = Frontend::get_task(
        &flame,
        Request::new(rpc::GetTaskRequest {
            session_id: id,
            task_id: tasks[0].id.to_string(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(full.spec.unwrap().input.unwrap().len(), 900_000);
}

#[tokio::test]
async fn duplicate_application_registration_returns_already_exists() {
    let directory = tempfile::tempdir().unwrap();
    let (_, controller, _) =
        task_test_controller(format!("fs://{}", directory.path().display())).await;
    let flame = test_flame(controller);
    let error = Frontend::register_application(
        &flame,
        Request::new(rpc::RegisterApplicationRequest {
            name: "test-app".into(),
            application: Some(rpc::ApplicationSpec::default()),
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::AlreadyExists);
}

/// Exact filters apply before paging, totals remain exact, and bad enums fail.
#[tokio::test]
async fn application_pages_filter_before_slicing_and_hide_credentials() {
    let (_, controller, _) = task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await;
    for number in 0..105 {
        controller
            .register_application(
                format!("paged-{number:03}"),
                ApplicationAttributes {
                    environments: [("SECRET".into(), "private".into())].into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let flame = test_flame(controller);
    let page = Frontend::list_applications(
        &flame,
        Request::new(ListApplicationsRequest {
            names: vec!["paged-001".into(), "paged-002".into(), "paged-003".into()],
            paging: Some(rpc::Paging {
                limit: 2,
                number: 2,
                total: None,
            }),
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(page.paging.unwrap().total, Some(3));
    assert_eq!(page.applications.len(), 1);
    let app = &page.applications[0];
    assert!(app.spec.as_ref().unwrap().environments.is_empty());
    let invalid = Frontend::list_nodes(
        &flame,
        Request::new(ListNodesRequest {
            state: Some(i32::MAX),
            ..Default::default()
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(invalid.code(), tonic::Code::InvalidArgument);
}

/// Invalid task identities fail validation before querying a missing owner.
#[tokio::test]
async fn task_lists_reject_nonpositive_ids_before_storage_lookup() {
    let (_, controller, _) = task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await;
    let flame = test_flame(controller);
    for ids in [vec![-1], vec![0], vec![1, -1], vec![i64::MIN]] {
        let error = Frontend::list_tasks(
            &flame,
            Request::new(rpc::ListTasksRequest {
                session_id: "absent-session".into(),
                ids,
                ..Default::default()
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert!(error.message().contains("task ids must be positive"));
    }
}

/// Every list endpoint rejects invalid paging rather than silently truncating it.
#[tokio::test]
async fn list_endpoints_reject_invalid_paging() {
    let (_, controller, id) = task_test_controller(format!(
        "fs://{}",
        tempfile::tempdir().unwrap().keep().display()
    ))
    .await;
    let flame = test_flame(controller);
    for (limit, number) in [(-1, 1), (1001, 1), (1, -1), (1000, i64::MAX)] {
        let paging = Some(rpc::Paging {
            limit,
            number,
            total: None,
        });
        let errors = [
            Frontend::list_applications(
                &flame,
                Request::new(ListApplicationsRequest {
                    paging,
                    ..Default::default()
                }),
            )
            .await
            .unwrap_err(),
            Frontend::list_sessions(
                &flame,
                Request::new(ListSessionsRequest {
                    paging,
                    ..Default::default()
                }),
            )
            .await
            .unwrap_err(),
            Frontend::list_nodes(
                &flame,
                Request::new(ListNodesRequest {
                    paging,
                    ..Default::default()
                }),
            )
            .await
            .unwrap_err(),
            Frontend::list_executors(
                &flame,
                Request::new(ListExecutorsRequest {
                    paging,
                    ..Default::default()
                }),
            )
            .await
            .unwrap_err(),
            Frontend::list_tasks(
                &flame,
                Request::new(rpc::ListTasksRequest {
                    session_id: id.clone(),
                    paging,
                    ..Default::default()
                }),
            )
            .await
            .unwrap_err(),
        ];
        for error in errors {
            assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
        }
    }
}

/// Opening a missing session preserves a descriptive NOT_FOUND error for SDK callers.
#[tokio::test]
async fn open_missing_session_without_spec_reports_not_found() {
    let directory = tempfile::tempdir().unwrap();
    for url in [
        format!("fs://{}", tempfile::tempdir().unwrap().keep().display()),
        format!("fs://{}", directory.path().display()),
    ] {
        let (_, controller, _) = task_test_controller(url).await;
        let flame = test_flame(controller);
        let error = Frontend::open_session(
            &flame,
            Request::new(rpc::OpenSessionRequest {
                session_id: "missing-session".into(),
                session: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
        assert!(
            error.message().to_lowercase().contains("not found"),
            "{error}"
        );
        assert!(error.message().contains("missing-session"));
    }
}

/// Metadata skipped during recovery is absent from the FSM owner view used by FOC.
#[tokio::test]
async fn exact_owner_lists_treat_skipped_metadata_as_absent() {
    let directory = tempfile::tempdir().unwrap();
    for path in ["applications/unreadable-app", "sessions/unreadable-session"] {
        let path = directory.path().join(path);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("metadata"), b"invalid").unwrap();
    }
    let (_, controller, id) =
        task_test_controller(format!("fs://{}", directory.path().display())).await;
    let flame = test_flame(controller.clone());
    let applications = Frontend::list_applications(
        &flame,
        Request::new(rpc::ListApplicationsRequest {
            names: vec!["unreadable-app".into()],
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert!(applications.applications.is_empty());
    assert_eq!(applications.paging.unwrap().total, Some(0));
    let sessions = Frontend::list_sessions(
        &flame,
        Request::new(rpc::ListSessionsRequest {
            ids: vec!["unreadable-session".into()],
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert!(sessions.sessions.is_empty());
    assert_eq!(sessions.paging.unwrap().total, Some(0));
    controller.close_session(id.clone()).await.unwrap();
    controller.delete_session(id.clone()).await.unwrap();
    let sessions = Frontend::list_sessions(
        &flame,
        Request::new(rpc::ListSessionsRequest {
            ids: vec![id],
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(sessions.paging.unwrap().total, Some(0));
}

#[tokio::test]
async fn session_create_and_open_preserve_volume_maps_without_feature_gates() {
    let directory = tempfile::tempdir().unwrap();
    for url in [
        format!("fs://{}", tempfile::tempdir().unwrap().keep().display()),
        format!("fs://{}", directory.path().display()),
    ] {
        let (_, controller, existing_id) = task_test_controller(url).await;
        let flame = test_flame(controller.clone());
        let spec = rpc::SessionSpec {
            application: "test-app".into(),
            resreq: controller
                .get_session(existing_id.clone())
                .await
                .unwrap()
                .resreq
                .map(Into::into),
            volumes: std::collections::HashMap::from([(
                "WorkSpace".into(),
                rpc::VolumeMount {
                    source: None,
                    mount_path: "/workspace".into(),
                    read_only: false,
                },
            )]),
            ..Default::default()
        };
        let new_id = format!("volume-request-{}", uuid::Uuid::new_v4());
        let created = Frontend::create_session(
            &flame,
            Request::new(rpc::CreateSessionRequest {
                session_id: new_id.clone(),
                session: Some(spec.clone()),
            }),
        )
        .await
        .unwrap()
        .into_inner();
        assert_eq!(
            created.spec.unwrap().volumes["workspace"].mount_path,
            "/workspace"
        );
        for session in [Some(spec.clone()), None] {
            let opened = Frontend::open_session(
                &flame,
                Request::new(rpc::OpenSessionRequest {
                    session_id: new_id.clone(),
                    session,
                }),
            )
            .await
            .unwrap()
            .into_inner();
            assert_eq!(
                opened.spec.unwrap().volumes["workspace"].mount_path,
                "/workspace"
            );
        }
        // Normal session-spec validation remains: reopening cannot replace an
        // existing session's immutable map with different mount requirements.
        let mismatch = Frontend::open_session(
            &flame,
            Request::new(rpc::OpenSessionRequest {
                session_id: existing_id.clone(),
                session: Some(spec),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(mismatch.code(), tonic::Code::InvalidArgument);
        assert!(mismatch.message().contains("volumes differ"));
        let existing = controller.get_session(existing_id).await.unwrap();
        assert!(existing.volumes.is_empty());
        assert!(existing.is_open());
    }
}
