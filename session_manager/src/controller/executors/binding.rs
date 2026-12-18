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

use chrono::Utc;
use stdng::{lock_ptr, logs::TraceFn, trace_fn, MutexPtr};

use crate::controller::executors::States;
use crate::model::ExecutorPtr;
use crate::storage::StoragePtr;
use common::apis::{
    Event, EventScope, ExecutorState, FlameResult, SessionID, SessionPtr, Task, TaskPtr,
    TaskResult, SESSION_BIND_FAILED, SESSION_RETRY_LIMIT_REACHED,
};
use common::FlameError;

pub struct BindingState {
    pub storage: StoragePtr,
    pub executor: ExecutorPtr,
}

impl BindingState {
    async fn bind_session_success(&self) -> Result<SessionID, FlameError> {
        let ssn_id = {
            let e = lock_ptr!(self.executor)?;
            e.ssn_id.clone().ok_or_else(|| {
                FlameError::InvalidState(format!(
                    "Executor <{}> has no bound session on successful bind completion",
                    e.id
                ))
            })?
        };
        self.storage.get_session_ptr(ssn_id.clone()).await?;

        let mut e = lock_ptr!(self.executor)?;
        e.set_state(ExecutorState::Bound);

        Ok(ssn_id)
    }

    async fn bind_session_failed(
        &self,
        result: &FlameResult,
    ) -> Result<Option<SessionID>, FlameError> {
        let executor = { lock_ptr!(self.executor)?.clone() };

        self.record_bind_failure(&executor, result).await?;

        {
            let mut e = lock_ptr!(self.executor)?;
            e.set_state(ExecutorState::Unbinding);
            e.ssn_id = None;
            e.task_id = None;
        }

        self.increment_session_retry_count(&executor).await?;
        Ok(None)
    }

    async fn increment_session_retry_count(
        &self,
        executor: &crate::model::Executor,
    ) -> Result<(), FlameError> {
        let ssn_id = executor.ssn_id.clone().ok_or_else(|| {
            FlameError::InvalidState(format!("Executor <{}> has no bound session", executor.id))
        })?;
        let ssn_ptr = match self.storage.get_session_ptr(ssn_id.clone()).await {
            Ok(session) => session,
            // A deleted session's late worker response must still complete
            // executor cleanup.
            Err(FlameError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let (scope, retry_count, retry_limit) = {
            let mut ssn = lock_ptr!(ssn_ptr)?;
            let was_ready = ssn.is_ready();
            ssn.retry_count = ssn.retry_count.saturating_add(1);
            // Late failures still count, but only crossing the limit wakes waiters.
            if !was_ready || ssn.is_ready() {
                return Ok(());
            }
            (EventScope::from(&*ssn), ssn.retry_count, ssn.retry_limit)
        };

        self.record_retry_limit_reached(scope, retry_count, retry_limit)
            .await?;
        Err(FlameError::SessionRetryLimitReached(ssn_id))
    }

    async fn record_bind_failure(
        &self,
        executor: &crate::model::Executor,
        result: &FlameResult,
    ) -> Result<(), FlameError> {
        let ssn_id = executor.ssn_id.clone().ok_or_else(|| {
            FlameError::InvalidState(format!("Executor <{}> has no bound session", executor.id))
        })?;
        let detail = result.message.clone().unwrap_or_default();

        self.storage
            .record_event(
                EventScope::session(ssn_id),
                Event {
                    code: SESSION_BIND_FAILED,
                    message: Some(format!(
                        "Executor <{}> on node <{}> failed to bind session with return_code <{}>: {}",
                        executor.id,
                        executor.node,
                        result.return_code,
                        detail
                    )),
                    creation_time: Utc::now(),
                },
            )
            .await
    }

    async fn record_retry_limit_reached(
        &self,
        event_scope: EventScope,
        retry_count: u32,
        retry_limit: u32,
    ) -> Result<(), FlameError> {
        self.storage
            .record_event(
                event_scope,
                Event {
                    code: SESSION_RETRY_LIMIT_REACHED,
                    message: Some(format!(
                        "Session retry limit reached after {}/{} failed attempts. Executors will unbind after running tasks finish. Resume the session to retry.",
                        retry_count, retry_limit
                    )),
                    creation_time: Utc::now(),
                },
            )
            .await
    }
}

#[async_trait::async_trait]
impl States for BindingState {
    async fn register_executor(&self) -> Result<(), FlameError> {
        trace_fn!("BindingState::register_executor");

        Err(FlameError::InvalidState("Executor is binding".to_string()))
    }

    async fn release_executor(&self) -> Result<(), FlameError> {
        trace_fn!("BindingState::release_executor");

        Err(FlameError::InvalidState("Executor is binding".to_string()))
    }

    async fn unregister_executor(&self) -> Result<(), FlameError> {
        trace_fn!("BindingState::unregister_executor");

        let mut e = lock_ptr!(self.executor)?;
        tracing::debug!(
            "Executor <{}> unregistering from binding state, moving to released",
            e.id
        );
        e.set_state(ExecutorState::Released);
        e.ssn_id = None;
        e.task_id = None;

        Ok(())
    }

    async fn bind_session(&self, ssn_ptr: SessionPtr) -> Result<(), FlameError> {
        trace_fn!("BindingState::bind_session");

        let ssn_id = {
            let ssn = lock_ptr!(ssn_ptr)?;
            ssn.id.clone()
        };

        let mut e = lock_ptr!(self.executor)?;
        e.ssn_id = Some(ssn_id);
        e.set_state(ExecutorState::Binding);

        Ok(())
    }

    async fn bind_session_completed(
        &self,
        result: Option<FlameResult>,
    ) -> Result<Option<SessionID>, FlameError> {
        trace_fn!("BindingState::bind_session_completed");

        match result.as_ref() {
            Some(result) if result.return_code != 0 => self.bind_session_failed(result).await,
            _ => self.bind_session_success().await.map(Some),
        }
    }

    async fn unbind_executor(&self) -> Result<(), FlameError> {
        trace_fn!("BindingState::unbind_executor");

        let mut e = lock_ptr!(self.executor)?;
        tracing::debug!(
            "Executor <{}> unbinding from binding state, session=<{:?}>",
            e.id,
            e.ssn_id
        );
        e.set_state(ExecutorState::Unbinding);

        Ok(())
    }

    async fn unbind_executor_completed(&self) -> Result<(), FlameError> {
        trace_fn!("BindingState::unbind_executor_completed");

        let mut e = lock_ptr!(self.executor)?;
        tracing::debug!(
            "Executor <{}> unbind completed from binding state, returning to idle",
            e.id
        );
        e.set_state(ExecutorState::Idle);
        e.ssn_id = None;
        e.task_id = None;

        Ok(())
    }

    async fn launch_task(
        &self,
        _ssn: SessionPtr,
        _task: TaskPtr,
    ) -> Result<Option<Task>, FlameError> {
        trace_fn!("BindingState::launch_task");

        Err(FlameError::InvalidState("Executor is binding".to_string()))
    }

    async fn complete_task(
        &self,
        _ssn: SessionPtr,
        _task: TaskPtr,
        _: TaskResult,
    ) -> Result<(), FlameError> {
        trace_fn!("BindingState::complete_task");

        Err(FlameError::InvalidState("Executor is binding".to_string()))
    }
}
