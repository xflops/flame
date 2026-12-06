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

#[tokio::test]
async fn test_register_executor_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Idle);
    let state = IdleState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.register_executor().await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
    assert_eq!(get_state(&exe_ptr).unwrap(), ExecutorState::Idle);
}

#[tokio::test]
async fn test_bind_session_transitions_to_binding() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Idle);
    let storage = create_mock_storage().await;

    let state = IdleState {
        storage,
        executor: exe_ptr.clone(),
    };

    let ssn = common::apis::Session {
        id: "ssn-1".to_string(),
        ..Default::default()
    };
    let ssn_ptr = new_ptr(ssn);

    let result = state.bind_session(ssn_ptr).await;

    assert!(result.is_ok());
    assert_eq!(get_state(&exe_ptr).unwrap(), ExecutorState::Binding);

    let exe = lock_ptr!(exe_ptr).unwrap();
    assert_eq!(exe.ssn_id, Some("ssn-1".to_string()));
}

#[tokio::test]
async fn test_release_executor_transitions_to_releasing() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Idle);
    let storage = create_mock_storage().await;

    let state = IdleState {
        storage,
        executor: exe_ptr.clone(),
    };

    let result = state.release_executor().await;

    assert!(result.is_ok());
    assert_eq!(get_state(&exe_ptr).unwrap(), ExecutorState::Releasing);
}

#[tokio::test]
async fn test_unregister_executor_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Idle);
    let state = IdleState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.unregister_executor().await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
}

#[tokio::test]
async fn test_bind_session_completed_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Idle);
    let state = IdleState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.bind_session_completed(None).await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
}

#[tokio::test]
async fn test_unbind_executor_is_idempotent_when_idle() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Idle);
    let state = IdleState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.unbind_executor().await;

    assert!(result.is_ok());
    assert!(state.unbind_executor_completed().await.is_ok());
}

#[tokio::test]
async fn test_launch_task_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Idle);
    let state = IdleState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let ssn_ptr = new_ptr(common::apis::Session::default());
    let task_ptr = new_ptr(common::apis::Task::default());
    let result = state.launch_task(ssn_ptr, task_ptr).await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
}

#[tokio::test]
async fn idle_cleanup_retries_preserve_resource_metadata() {
    let executor = create_test_executor("exe-1", ExecutorState::Idle);
    lock_ptr!(executor).unwrap().volumes.insert(
        "data".into(),
        common::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    );
    let retained = lock_ptr!(executor).unwrap().volumes.clone();
    let state = IdleState {
        storage: create_mock_storage().await,
        executor,
    };
    assert!(state.unbind_executor().await.is_ok());
    assert!(state.unbind_executor_completed().await.is_ok());
    assert_eq!(lock_ptr!(state.executor).unwrap().volumes, retained);
}

#[tokio::test]
async fn binding_transition_preserves_resource_metadata() {
    let executor = create_test_executor("exe-1", ExecutorState::Idle);
    let existing = std::collections::HashMap::from([(
        "retained".into(),
        common::apis::VolumeMount {
            source: None,
            mount_path: "/retained".into(),
            read_only: false,
        },
    )]);
    lock_ptr!(executor).unwrap().volumes = existing.clone();
    let state = IdleState {
        storage: create_mock_storage().await,
        executor: executor.clone(),
    };
    let session = new_ptr(common::apis::Session {
        id: "next-session".into(),
        volumes: std::collections::HashMap::from([(
            "different".into(),
            common::apis::VolumeMount {
                source: None,
                mount_path: "/different".into(),
                read_only: true,
            },
        )]),
        ..Default::default()
    });
    state.bind_session(session).await.unwrap();
    let executor = lock_ptr!(executor).unwrap();
    assert_eq!(executor.state, ExecutorState::Binding);
    assert_eq!(executor.ssn_id.as_deref(), Some("next-session"));
    assert_eq!(executor.volumes, existing);
}
