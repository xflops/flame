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

use async_trait::async_trait;
use stdng::{await_ptr, logs::TraceFn, trace_fn};

use crate::client::BackendClient;
use crate::executor::Executor;
use crate::states::State;
use common::apis::ExecutorState;
use common::FlameError;

#[derive(Clone)]
pub struct UnbindingState {
    pub client: BackendClient,
    pub executor: Executor,
}

#[async_trait]
impl State for UnbindingState {
    async fn execute(&mut self) -> Result<Executor, FlameError> {
        trace_fn!("UnbindingState::execute");

        // A failed normal bind can legitimately have no service after cleanup.
        // Without local session context, report the missing service for restart.
        if self.executor.session.is_none() && self.executor.shim_instance.is_none() {
            return Err(FlameError::InvalidState(
                "no shim instance in unbinding state".to_string(),
            ));
        }

        self.client.unbind_executor(&self.executor.clone()).await?;
        self.leave_session().await?;

        self.client
            .unbind_executor_completed(&self.executor.clone())
            .await?;

        self.unbind_completed();

        Ok(self.executor.clone())
    }
}

impl UnbindingState {
    async fn leave_session(&mut self) -> Result<(), FlameError> {
        self.executor.volumes = if let Some(shim_ptr) = self.executor.shim_instance.clone() {
            await_ptr!(shim_ptr).on_session_leave().await?
        } else {
            tracing::debug!(
                "Executor <{}> has no shim instance during unbinding; skip on_session_leave",
                self.executor.id
            );
            Default::default()
        };
        Ok(())
    }

    fn unbind_completed(&mut self) {
        self.executor.task = None;
        self.executor.session = None;

        // After unbound from session, the executor is idle now.
        self.executor.state = ExecutorState::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appmgr::ApplicationManager;
    use crate::devices::DeviceManager;
    use crate::shims::{SessionEnterResponse, Shim, ShimPtr, TaskInvokeResponse};
    use common::apis::{ResourceRequirement, SessionContext, Shim as ShimType, TaskContext};
    use std::sync::Arc;
    use stdng::async_ptr;

    struct TestShim {
        fail_leave: bool,
        retained_volumes: std::collections::HashMap<String, common::apis::VolumeMount>,
    }

    #[async_trait]
    impl Shim for TestShim {
        async fn create_instance(
            &mut self,
            _app_manager: Arc<ApplicationManager>,
        ) -> Result<(), FlameError> {
            unreachable!()
        }

        async fn on_session_enter(
            &mut self,
            _ctx: &SessionContext,
        ) -> Result<SessionEnterResponse, FlameError> {
            unreachable!()
        }

        async fn on_task_invoke(
            &mut self,
            _ctx: &TaskContext,
        ) -> Result<TaskInvokeResponse, FlameError> {
            unreachable!()
        }

        async fn on_session_leave(
            &mut self,
        ) -> Result<std::collections::HashMap<String, common::apis::VolumeMount>, FlameError>
        {
            if self.fail_leave {
                Err(FlameError::Internal("session cleanup failed".to_string()))
            } else {
                Ok(self.retained_volumes.clone())
            }
        }

        async fn destroy_instance(&mut self) -> Result<(), FlameError> {
            unreachable!("application-scoped service must survive session unbind")
        }
    }

    #[tokio::test]
    async fn successful_unbind_retains_application_instance() {
        let gpu_workdir = tempfile::tempdir().unwrap();
        let allocator = crate::devices::gpu::GpuManager::new()
            .with_workdir(gpu_workdir.path())
            .with_inventory(vec!["GPU-a".to_string()])
            .unwrap();
        let shim: ShimPtr = async_ptr(TestShim {
            fail_leave: false,
            retained_volumes: Default::default(),
        });
        let executor = Executor {
            id: "executor-1".to_string(),
            application: "test-app".to_string(),
            resreq: ResourceRequirement {
                gpu: 1,
                ..Default::default()
            },
            assignments: std::collections::HashMap::from([(
                crate::devices::GPU.to_string(),
                allocator
                    .allocate(&crate::devices::test_executor(
                        (common::apis::ResourceRequirement {
                            gpu: 1,
                            ..Default::default()
                        })
                        .clone(),
                    ))
                    .unwrap(),
            )]),
            node: "node-1".to_string(),
            shim: ShimType::Host,
            session: None,
            task: None,
            context: None,
            app_mgr: None,
            dev_mgr: None,
            shim_instance: Some(shim.clone()),
            volumes: Default::default(),
            state: ExecutorState::Unbinding,
        };
        let mut state = UnbindingState {
            client: BackendClient::default(),
            executor,
        };

        state.unbind_completed();

        assert_eq!(state.executor.state, ExecutorState::Idle);
        assert!(allocator
            .allocate(&crate::devices::test_executor(
                (common::apis::ResourceRequirement {
                    gpu: 1,
                    ..Default::default()
                })
                .clone()
            ))
            .is_err());
        assert_eq!(
            state
                .executor
                .assignments
                .get(crate::devices::GPU)
                .unwrap()
                .devices(),
            ["GPU-a"]
        );
        assert!(Arc::ptr_eq(
            state.executor.shim_instance.as_ref().unwrap(),
            &shim
        ));
    }

    #[tokio::test]
    async fn failed_session_leave_preserves_instance_for_retry() {
        let shim: ShimPtr = async_ptr(TestShim {
            fail_leave: true,
            retained_volumes: Default::default(),
        });
        let executor = Executor {
            id: "executor-1".to_string(),
            application: "test-app".to_string(),
            resreq: ResourceRequirement::default(),
            assignments: Default::default(),
            node: "node-1".to_string(),
            shim: ShimType::Host,
            session: None,
            task: None,
            context: None,
            app_mgr: None,
            dev_mgr: None,
            shim_instance: Some(shim.clone()),
            volumes: Default::default(),
            state: ExecutorState::Unbinding,
        };
        let mut state = UnbindingState {
            client: BackendClient::default(),
            executor,
        };

        assert!(state.leave_session().await.is_err());

        assert!(Arc::ptr_eq(
            state.executor.shim_instance.as_ref().unwrap(),
            &shim
        ));
    }
    #[tokio::test]
    async fn volume_leave_failure_preserves_binding_and_blocks_cleanup_acknowledgement() {
        let shim: ShimPtr = async_ptr(TestShim {
            fail_leave: true,
            retained_volumes: Default::default(),
        });
        let executor = Executor {
            id: "executor-volume".into(),
            application: "test-app".into(),
            resreq: ResourceRequirement::default(),
            assignments: Default::default(),
            node: "node-1".into(),
            shim: ShimType::Host,
            session: None,
            task: None,
            context: None,
            app_mgr: None,
            dev_mgr: None,
            shim_instance: Some(shim.clone()),
            state: ExecutorState::Unbinding,
            volumes: [(
                "workspace".into(),
                common::apis::VolumeMount {
                    mount_path: "/workspace".into(),
                    read_only: false,
                },
            )]
            .into(),
        };
        let mut state = UnbindingState {
            client: BackendClient::default(),
            executor,
        };
        assert!(state.leave_session().await.is_err());
        assert_eq!(state.executor.state, ExecutorState::Unbinding);
        assert!(state.executor.volumes.contains_key("workspace"));
        assert!(Arc::ptr_eq(
            state.executor.shim_instance.as_ref().unwrap(),
            &shim
        ));
    }
    #[tokio::test]
    async fn runtime_cleanup_decides_remaining_ownership_for_every_shim() {
        let mounts = std::collections::HashMap::from([(
            "workspace".into(),
            common::apis::VolumeMount {
                mount_path: "/workspace".into(),
                read_only: false,
            },
        )]);
        for shim_type in [ShimType::Host, ShimType::Cri] {
            for retained in [std::collections::HashMap::new(), mounts.clone()] {
                let shim: ShimPtr = async_ptr(TestShim {
                    fail_leave: false,
                    retained_volumes: retained.clone(),
                });
                let mut state = UnbindingState {
                    client: BackendClient::default(),
                    executor: Executor {
                        id: "executor-ownership".into(),
                        application: "app".into(),
                        resreq: Default::default(),
                        assignments: Default::default(),
                        app_mgr: None,
                        dev_mgr: None,
                        node: "node".into(),
                        shim: shim_type,
                        session: None,
                        task: None,
                        context: None,
                        shim_instance: Some(shim.clone()),
                        volumes: mounts.clone(),
                        state: ExecutorState::Unbinding,
                    },
                };
                state.leave_session().await.unwrap();
                state.unbind_completed();
                assert_eq!(state.executor.volumes, retained);
                assert_eq!(state.executor.state, ExecutorState::Idle);
                assert!(Arc::ptr_eq(
                    state.executor.shim_instance.as_ref().unwrap(),
                    &shim
                ));
            }
        }
    }
}
