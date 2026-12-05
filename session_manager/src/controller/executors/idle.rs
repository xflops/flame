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

use stdng::{lock_ptr, logs::TraceFn, trace_fn, MutexPtr};

use crate::controller::executors::States;
use crate::model::ExecutorPtr;
use crate::storage::StoragePtr;

use common::apis::{ExecutorState, FlameResult, SessionPtr, Task, TaskPtr, TaskResult};
use common::FlameError;

pub struct IdleState {
    pub storage: StoragePtr,
    pub executor: ExecutorPtr,
}

#[async_trait::async_trait]
impl States for IdleState {
    async fn register_executor(&self) -> Result<(), FlameError> {
        trace_fn!("IdleState::register_executor");

        Err(FlameError::InvalidState("Executor is idle".to_string()))
    }

    async fn bind_session(&self, ssn_ptr: SessionPtr) -> Result<(), FlameError> {
        trace_fn!("IdleState::bind_session");

        let (ssn_id, mounts) = {
            let ssn = lock_ptr!(ssn_ptr)?;
            (ssn.id.clone(), ssn.volumes.clone())
        };

        let mut e = lock_ptr!(self.executor)?;
        stdng::ensure!(
            e.volumes.is_empty() || e.volumes == mounts,
            FlameError::InvalidState("executor volume mounts do not match this binding".into())
        )?;
        e.volumes = mounts;
        e.ssn_id = Some(ssn_id);
        e.set_state(ExecutorState::Binding);

        Ok(())
    }

    async fn unregister_executor(&self) -> Result<(), FlameError> {
        trace_fn!("IdleState::unregister_executor");

        Err(FlameError::InvalidState("Executor is idle".to_string()))
    }

    async fn release_executor(&self) -> Result<(), FlameError> {
        trace_fn!("IdleState::release_executor");

        let mut e = lock_ptr!(self.executor)?;
        e.set_state(ExecutorState::Releasing);

        Ok(())
    }

    async fn bind_session_completed(&self, _result: Option<FlameResult>) -> Result<(), FlameError> {
        trace_fn!("IdleState::bind_session_completed");

        Err(FlameError::InvalidState("Executor is idle".to_string()))
    }

    async fn unbind_executor(&self) -> Result<(), FlameError> {
        let executor = lock_ptr!(self.executor)?;
        stdng::ensure!(
            executor.ssn_id.is_none() && executor.task_id.is_none(),
            FlameError::InvalidState("idle executor still has binding cleanup".into())
        )?;
        Ok(())
    }

    async fn unbind_executor_completed(
        &self,
        retained_volumes: std::collections::HashMap<String, common::apis::VolumeMount>,
    ) -> Result<(), FlameError> {
        let executor = lock_ptr!(self.executor)?;
        stdng::ensure!(
            executor.volumes == retained_volumes
                && executor.ssn_id.is_none()
                && executor.task_id.is_none(),
            FlameError::InvalidState("idle executor still has binding cleanup".into())
        )?;
        Ok(())
    }

    async fn launch_task(
        &self,
        _ssn: SessionPtr,
        _task: TaskPtr,
    ) -> Result<Option<Task>, FlameError> {
        trace_fn!("IdleState::launch_task");

        Err(FlameError::InvalidState("Executor is idle".to_string()))
    }

    async fn complete_task(
        &self,
        _ssn: SessionPtr,
        _task: TaskPtr,
        _: TaskResult,
    ) -> Result<(), FlameError> {
        trace_fn!("IdleState::complete_task");

        Err(FlameError::InvalidState("Executor is idle".to_string()))
    }
}
