/*
Copyright 2026 The Flame Authors.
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
use common::apis::VolumeMount;
use std::collections::HashMap;

fn mounts() -> HashMap<String, VolumeMount> {
    HashMap::from([(
        "data".into(),
        VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    )])
}

async fn executor_with_mounts(state: ExecutorState) -> (ControllerPtr, String) {
    let controller = new_ptr(create_test_storage().await);
    let id = create_binding_executor(&controller, "volume-ack-session").await;
    let executor = controller.storage.get_executor_ptr(id.clone()).unwrap();
    let mut snapshot = { lock_ptr!(executor).unwrap().clone() };
    snapshot.volumes = mounts();
    snapshot.set_state(state);
    if state == ExecutorState::Idle {
        snapshot.ssn_id = None;
        snapshot.task_id = None;
    }
    controller.storage.update_executor(&snapshot).await.unwrap();
    (controller, id)
}

#[tokio::test]
async fn session_unbind_preserves_executor_volume_ownership_until_release() {
    for shim in [Shim::Host, Shim::Cri] {
        let (controller, id) = executor_with_mounts(ExecutorState::Unbinding).await;
        let executor = controller.storage.get_executor_ptr(id.clone()).unwrap();
        let mut snapshot = { lock_ptr!(executor).unwrap().clone() };
        snapshot.shim = shim;
        controller.storage.update_executor(&snapshot).await.unwrap();

        controller
            .unbind_executor_completed(id.clone())
            .await
            .unwrap();
        {
            let executor = lock_ptr!(executor).unwrap();
            assert_eq!(executor.state, ExecutorState::Idle);
            assert_eq!(executor.volumes, mounts());
            assert!(executor.ssn_id.is_none());
        }
        // Repeated acknowledgements do not change executor-owned resources.
        controller
            .unbind_executor_completed(id.clone())
            .await
            .unwrap();
        controller.release_executor(id.clone()).await.unwrap();
        assert_eq!(lock_ptr!(executor).unwrap().volumes, mounts());
        controller.unregister_executor(id.clone()).await.unwrap();
        assert!(controller.storage.get_executor_ptr(id).is_err());
        assert_eq!(lock_ptr!(executor).unwrap().state, ExecutorState::Released);
        assert!(lock_ptr!(executor).unwrap().volumes.is_empty());
    }
}

#[tokio::test]
async fn rejected_lifecycle_transition_does_not_change_resource_ownership() {
    let (controller, id) = executor_with_mounts(ExecutorState::Bound).await;
    assert!(controller
        .unbind_executor_completed(id.clone())
        .await
        .is_err());
    let executor = controller.storage.get_executor_ptr(id).unwrap();
    let executor = lock_ptr!(executor).unwrap();
    assert_eq!(executor.state, ExecutorState::Bound);
    assert_eq!(executor.volumes, mounts());
}
