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
use bytes::Bytes;

async fn engine(kind: &str) -> (EnginePtr, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", dir.path().display());
    let engine = connect(&url).await.unwrap();
    engine
        .register_application("history".into(), ApplicationAttributes::default())
        .await
        .unwrap();
    engine
        .create_session(SessionAttributes {
            id: "history".into(),
            recoverable: kind != "memory",
            application: "history".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    (engine, dir)
}

#[tokio::test]
async fn finished_reads_return_all_terminal_tasks_and_recovery_reads_all_tasks() {
    for kind in ["fs", "memory"] {
        let (engine, _dir) = engine(kind).await;
        for state in [TaskState::Succeed, TaskState::Failed, TaskState::Cancelled] {
            let task = engine
                .create_task("history".into(), Some(Bytes::from("input")), None)
                .await
                .unwrap();
            engine
                .update_task_result(
                    task.clone(),
                    TaskResult {
                        state,
                        output: Some(Bytes::from("output")),
                        message: None,
                    },
                )
                .await
                .unwrap();
        }
        engine
            .create_task("history".into(), None, None)
            .await
            .unwrap();
        let running = engine
            .create_task("history".into(), None, None)
            .await
            .unwrap();
        engine
            .update_task_state(running.clone(), TaskState::Running, None)
            .await
            .unwrap();
        let all = engine
            .find_task_metadata(&TaskFilter::by_session("history"))
            .await
            .unwrap();
        assert_eq!(all.len(), 5, "{kind}");
        let finished = engine
            .find_task_metadata(&TaskFilter::terminal("history"))
            .await
            .unwrap();
        assert_eq!(finished.len(), 3, "{kind}");
        let active = engine
            .find_task_metadata(&TaskFilter::non_terminal("history"))
            .await
            .unwrap();
        assert_eq!(active.len(), 2, "{kind}");
        assert!(active.iter().all(|task| !task.state.is_terminal()));
        let mixed = engine
            .find_task_metadata(&TaskFilter::by_session_states(
                "history",
                vec![TaskState::Pending, TaskState::Failed],
            ))
            .await
            .unwrap();
        assert_eq!(mixed.len(), 2, "{kind}");
        assert!(mixed
            .iter()
            .all(|task| matches!(task.state, TaskState::Pending | TaskState::Failed)));
        let empty = TaskFilter::by_session_states("history", Vec::<TaskState>::new());
        assert!(
            engine.find_task_metadata(&empty).await.unwrap().is_empty(),
            "{kind}"
        );
        let repeated =
            TaskFilter::by_session_states("history", vec![TaskState::Pending, TaskState::Pending]);
        assert_eq!(
            engine.find_task_metadata(&repeated).await.unwrap().len(),
            1,
            "{kind}"
        );
        for metadata in finished {
            assert!(metadata.input.is_none() && metadata.output.is_none());
            let task = engine.get_task(metadata.gid()).await.unwrap();
            assert!(task.state.is_terminal());
            assert_eq!(task.input, Some(Bytes::from("input")));
            assert_eq!(task.output, Some(Bytes::from("output")));
        }
        assert!(matches!(
            engine
                .find_task_metadata(&TaskFilter::by_session("missing"))
                .await,
            Err(FlameError::NotFound(_))
        ));
        assert!(matches!(
            engine
                .find_task_metadata(&TaskFilter::terminal("missing"))
                .await,
            Err(FlameError::NotFound(_))
        ));
        assert!(matches!(
            engine
                .find_task_metadata(&TaskFilter::by_session_states(
                    "missing",
                    Vec::<TaskState>::new()
                ))
                .await,
            Err(FlameError::NotFound(_))
        ));
    }
}

#[tokio::test]
async fn nonrecoverable_retains_task_records_and_payloads_after_completion() {
    let (engine, _dir) = engine("memory").await;
    assert!(matches!(
        engine.create_task("missing".into(), None, None).await,
        Err(FlameError::NotFound(_))
    ));
    let created = engine
        .create_task(
            "history".into(),
            Some(Bytes::from_static(b"input")),
            Some(TaskOptions {
                affinity: [Bytes::from_static(b"affinity")].into_iter().collect(),
            }),
        )
        .await
        .unwrap();
    let running = engine
        .update_task_state(created.clone(), TaskState::Running, None)
        .await
        .unwrap();
    assert_eq!(running.version, created.version + 1);
    assert_eq!(running.state, TaskState::Running);
    assert_eq!(running.completion_time, None);
    assert_eq!(running.input, created.input);
    assert_eq!(running.affinity, created.affinity);
    let finished = engine
        .update_task_result(
            running.clone(),
            TaskResult {
                state: TaskState::Failed,
                output: Some(Bytes::from_static(b"output")),
                message: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(finished.version, running.version + 1);
    assert_eq!(finished.state, TaskState::Failed);
    assert!(finished.completion_time.is_some());
    assert_eq!(finished.output, Some(Bytes::from_static(b"output")));
    assert_eq!(finished.input, created.input);
    assert_eq!(finished.affinity, created.affinity);
    let cancellable = engine
        .create_task("history".into(), None, None)
        .await
        .unwrap();
    let terminal_state = engine
        .update_task_state(cancellable.clone(), TaskState::Cancelled, None)
        .await
        .unwrap();
    assert!(terminal_state.completion_time.is_some());
    assert_eq!(terminal_state.version, cancellable.version + 1);
    let stored = engine.get_task(created.gid()).await.unwrap();
    assert_eq!(stored.state, finished.state);
    assert_eq!(stored.version, finished.version);
    assert_eq!(stored.input, created.input);
    assert_eq!(stored.output, finished.output);
    assert_eq!(stored.affinity, created.affinity);
    assert_eq!(
        engine
            .find_task_metadata(&TaskFilter::terminal("history"))
            .await
            .unwrap()
            .len(),
        2
    );
    let metadata = engine.get_session("history".into()).await.unwrap();
    // Both modes return session headers while open; authoritative history is
    // available through task records and final counters are rebuilt on close.
    assert_eq!(
        engine.get_task(finished.gid()).await.unwrap().state,
        TaskState::Failed
    );
    assert_eq!(
        engine.get_task(terminal_state.gid()).await.unwrap().state,
        TaskState::Cancelled
    );
    assert!(metadata.tasks.is_empty());
    assert!(metadata.tasks_index.is_empty());

    let missing = Task {
        ssn_id: "missing".into(),
        ..running.clone()
    };
    assert!(matches!(
        engine
            .update_task_state(missing.clone(), TaskState::Running, None)
            .await,
        Err(FlameError::NotFound(_))
    ));
    assert!(matches!(
        engine
            .update_task_result(missing, TaskResult::default())
            .await,
        Err(FlameError::NotFound(_))
    ));
    let closed = engine.close_session("history".into()).await.unwrap();
    assert_eq!(
        closed.task_counts,
        TaskCounts {
            failed: 1,
            cancelled: 1,
            ..Default::default()
        }
    );
    assert!(matches!(
        engine.create_task("history".into(), None, None).await,
        Err(FlameError::InvalidState(_))
    ));
    assert!(matches!(
        engine
            .update_task_state(running.clone(), TaskState::Running, None)
            .await,
        Err(FlameError::InvalidState(_))
    ));
    assert!(matches!(
        engine
            .update_task_result(running, TaskResult::default())
            .await,
        Err(FlameError::InvalidState(_))
    ));
}

#[tokio::test]
async fn updates_use_engine_records_instead_of_cached_fields() {
    for kind in ["fs", "memory"] {
        let (engine, _dir) = engine(kind).await;
        let created = engine
            .create_task(
                "history".into(),
                Some(Bytes::from_static(b"stored input")),
                None,
            )
            .await
            .unwrap();
        let stale = Task {
            version: 99,
            state: TaskState::Succeed,
            input: Some(Bytes::from_static(b"cached input")),
            output: Some(Bytes::from_static(b"cached output")),
            ..created.clone()
        };
        let running = engine
            .update_task_state(stale.clone(), TaskState::Running, None)
            .await
            .unwrap();
        assert_eq!(running.version, created.version + 1, "{kind}");
        assert_eq!(running.state, TaskState::Running, "{kind}");
        assert_eq!(running.input, created.input, "{kind}");
        assert_eq!(running.output, None, "{kind}");
        let finished = engine
            .update_task_result(
                stale,
                TaskResult {
                    state: TaskState::Succeed,
                    output: Some(Bytes::from_static(b"result")),
                    message: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(finished.version, running.version + 1, "{kind}");
        assert_eq!(finished.input, created.input, "{kind}");
        assert_eq!(
            finished.output,
            Some(Bytes::from_static(b"result")),
            "{kind}"
        );
    }
}

#[tokio::test]
async fn close_returns_final_counts_and_repeated_close_keeps_them() {
    for kind in ["fs", "memory"] {
        let (engine, _dir) = engine(kind).await;
        let mut running = None;
        for state in [
            TaskState::Pending,
            TaskState::Pending,
            TaskState::Running,
            TaskState::Succeed,
            TaskState::Failed,
            TaskState::Cancelled,
        ] {
            let task = engine
                .create_task("history".into(), None, None)
                .await
                .unwrap();
            let task = engine.update_task_state(task, state, None).await.unwrap();
            if state == TaskState::Running {
                running = Some(task);
            }
        }
        assert!(
            engine.close_session("history".into()).await.is_err(),
            "{kind}"
        );
        if kind != "memory" {
            assert!(
                !engine
                    .get_session("history".into())
                    .await
                    .unwrap()
                    .is_closed(),
                "{kind}"
            );
        }
        engine
            .update_task_state(running.unwrap(), TaskState::Failed, None)
            .await
            .unwrap();
        let closed = engine.close_session("history".into()).await.unwrap();
        assert!(closed.is_closed());
        assert_eq!(
            closed.task_counts,
            TaskCounts {
                pending: 0,
                running: 0,
                succeed: 1,
                failed: 2,
                cancelled: 3,
            },
            "{kind}"
        );
        for task_id in [1, 2] {
            let result = engine
                .get_task(TaskGID {
                    ssn_id: "history".into(),
                    task_id,
                })
                .await;
            if kind == "memory" {
                assert!(matches!(result, Err(FlameError::NotFound(_))));
                continue;
            }
            let task = result.unwrap();
            assert_eq!(task.state, TaskState::Cancelled, "{kind}");
            assert_eq!(task.version, 3, "{kind}");
            assert!(task.completion_time.is_some(), "{kind}");
        }
        let repeated = engine.close_session("history".into()).await.unwrap();
        assert_eq!(repeated.task_counts, closed.task_counts, "{kind}");
        assert_eq!(repeated.version, closed.version, "{kind}");
        assert_eq!(repeated.completion_time, closed.completion_time, "{kind}");
    }
}

#[tokio::test]
async fn close_and_running_transition_are_serialized() {
    for kind in ["fs", "memory"] {
        let (engine, _dir) = engine(kind).await;
        let task = engine
            .create_task("history".into(), None, None)
            .await
            .unwrap();
        let (close, launch) = tokio::join!(
            engine.close_session("history".into()),
            engine.update_task_state(task.clone(), TaskState::Running, None)
        );
        assert_ne!(close.is_ok(), launch.is_ok(), "{kind}");
        let stored = engine.get_task(task.gid()).await;
        if close.is_ok() {
            if kind == "memory" {
                assert!(matches!(stored, Err(FlameError::NotFound(_))));
                assert_eq!(close.unwrap().task_counts.cancelled, 1);
            } else {
                assert_eq!(stored.unwrap().state, TaskState::Cancelled);
            }
            assert!(engine
                .create_task("history".into(), None, None)
                .await
                .is_err());
        } else {
            assert_eq!(stored.unwrap().state, TaskState::Running);
            assert!(!engine
                .get_session("history".into())
                .await
                .unwrap()
                .is_closed());
        }
    }
}
