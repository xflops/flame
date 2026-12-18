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
async fn test_bind_session_completed_transitions_to_bound() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let storage = create_mock_storage().await;
    let (ssn_id, ssn_ptr) = create_stored_test_session(&storage).await;
    let application = lock_ptr!(ssn_ptr).unwrap().application.clone();
    {
        let mut exe = lock_ptr!(exe_ptr).unwrap();
        exe.application = application.clone();
        exe.ssn_id = Some(ssn_id.clone());
    }

    let state = BindingState {
        storage,
        executor: exe_ptr.clone(),
    };

    let result = state.bind_session_completed(None).await;

    assert_eq!(result.unwrap(), Some(ssn_id));
    let executor = lock_ptr!(exe_ptr).unwrap();
    assert_eq!(executor.state, ExecutorState::Bound);
    assert_eq!(executor.application, application);
}

#[tokio::test]
async fn test_successful_bind_session_completed_without_session_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let storage = create_mock_storage().await;

    let state = BindingState {
        storage,
        executor: exe_ptr.clone(),
    };

    let result = state.bind_session_completed(None).await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
    assert_eq!(get_state(&exe_ptr).unwrap(), ExecutorState::Binding);
}

#[tokio::test]
async fn test_failed_bind_session_completed_transitions_to_unbinding() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let storage = create_mock_storage().await;
    let (ssn_id, ssn_ptr) = create_stored_test_session(&storage).await;
    let application = lock_ptr!(ssn_ptr).unwrap().application.clone();
    {
        let mut exe = lock_ptr!(exe_ptr).unwrap();
        exe.application = application.clone();
        exe.ssn_id = Some(ssn_id.clone());
        exe.task_id = Some(1);
    }

    let state = BindingState {
        storage: storage.clone(),
        executor: exe_ptr.clone(),
    };

    let result = state
        .bind_session_completed(Some(FlameResult {
            return_code: -1,
            message: Some("enter failed".to_string()),
        }))
        .await;

    assert_eq!(result.unwrap(), None);
    {
        let exe = lock_ptr!(exe_ptr).unwrap();
        assert_eq!(exe.state, ExecutorState::Unbinding);
        assert_eq!(exe.application, application);
        assert_eq!(exe.ssn_id, None);
        assert_eq!(exe.task_id, None);
    }

    let session = storage.get_session(ssn_id).await.unwrap();
    assert_eq!(session.retry_count, 1);
    assert_eq!(
        session
            .events
            .iter()
            .filter(|event| event.code == common::apis::SESSION_BIND_FAILED)
            .count(),
        1
    );
}

#[tokio::test]
async fn retry_limit_error_still_detaches_the_failed_executor() {
    let storage = create_mock_storage().await;
    let (id, session) = create_stored_test_session(&storage).await;
    lock_ptr!(session).unwrap().retry_limit = 1;
    let executor = create_test_executor("exe-1", ExecutorState::Binding);
    lock_ptr!(executor).unwrap().ssn_id = Some(id.clone());
    let state = BindingState {
        storage,
        executor: executor.clone(),
    };
    let result = state
        .bind_session_completed(Some(FlameResult {
            return_code: -1,
            message: None,
        }))
        .await;
    assert!(
        matches!(result, Err(FlameError::SessionRetryLimitReached(session_id)) if session_id == id)
    );
    let executor = lock_ptr!(executor).unwrap();
    assert_eq!(executor.state, ExecutorState::Unbinding);
    assert!(executor.ssn_id.is_none());
}

#[tokio::test]
async fn test_bind_session_is_idempotent() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let storage = create_mock_storage().await;

    let state = BindingState {
        storage,
        executor: exe_ptr.clone(),
    };

    let ssn = common::apis::Session {
        id: "ssn-2".to_string(),
        ..Default::default()
    };
    let ssn_ptr = new_ptr(ssn);

    let result = state.bind_session(ssn_ptr).await;

    assert!(result.is_ok());
    assert_eq!(get_state(&exe_ptr).unwrap(), ExecutorState::Binding);
}

#[tokio::test]
async fn test_register_executor_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let state = BindingState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.register_executor().await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
}

#[tokio::test]
async fn test_release_executor_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let state = BindingState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.release_executor().await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
}

#[tokio::test]
async fn test_unregister_executor_transitions_to_released() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    {
        let mut exe = lock_ptr!(exe_ptr).unwrap();
        exe.ssn_id = Some("ssn-1".to_string());
        exe.task_id = Some(1);
    }
    let state = BindingState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.unregister_executor().await;

    assert!(result.is_ok());
    let exe = lock_ptr!(exe_ptr).unwrap();
    assert_eq!(exe.state, ExecutorState::Released);
    assert_eq!(exe.ssn_id, None);
    assert_eq!(exe.task_id, None);
}

#[tokio::test]
async fn test_unbind_executor_transitions_to_unbinding() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let state = BindingState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let result = state.unbind_executor().await;

    assert!(result.is_ok());
    assert_eq!(get_state(&exe_ptr).unwrap(), ExecutorState::Unbinding);
}

#[tokio::test]
async fn test_launch_task_fails() {
    let exe_ptr = create_test_executor("exe-1", ExecutorState::Binding);
    let state = BindingState {
        storage: create_mock_storage().await,
        executor: exe_ptr.clone(),
    };

    let ssn_ptr = new_ptr(common::apis::Session::default());
    let task_ptr = new_ptr(common::apis::Task::default());
    let result = state.launch_task(ssn_ptr, task_ptr).await;

    assert!(result.is_err());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
}
