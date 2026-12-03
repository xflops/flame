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

use std::sync::Arc;

use async_trait::async_trait;
use common::apis::{Event, EventScope, Volume, VolumeState};
use common::FlameError;

use super::engine;
use crate::controller::ControllerPtr;

mod deleting;
mod failed;
mod provisioning;
mod ready;

pub use deleting::DeletingState;
pub use failed::FailedState;
pub use provisioning::ProvisioningState;
pub use ready::ReadyState;

#[async_trait]
pub trait State: Send + Sync {
    fn controller(&self) -> &ControllerPtr;
    fn client(&self) -> &Arc<dyn engine::Controller>;
    fn volume(&self) -> &Volume;

    async fn execute(&mut self) -> Result<Volume, FlameError>;

    async fn current(&self) -> Result<Volume, FlameError> {
        let observed = self.volume();
        let current = self
            .controller()
            .get_volume(observed.name())
            .await?
            .ok_or_else(|| {
                FlameError::NotFound(format!("volume <{}> not found", observed.name()))
            })?;
        if current.id != observed.id {
            return Err(FlameError::VersionMismatch(format!(
                "volume <{}> was replaced",
                observed.name()
            )));
        }
        Ok(current)
    }

    /// Save canonical driver identity before any backend allocation. Metadata
    /// guards remain in Storage and never span a CSI request.
    async fn identify(&self, volume: Volume) -> Result<Volume, FlameError> {
        if volume.driver_name.is_some() {
            return Ok(volume);
        }
        let name = self.client().identity().await?;
        let mut current = self.current().await?;
        current.driver_name = Some(name);
        self.controller().update_volume(&current).await
    }

    async fn failure(&self, code: i32, operation: &str, error: &FlameError) {
        let _ = self
            .controller()
            .record_event(
                EventScope::from(self.volume()),
                Event {
                    code,
                    message: Some(format!("Volume {operation} failed: {error}")),
                    creation_time: chrono::Utc::now(),
                },
            )
            .await;
    }
}

pub fn from(
    controller: ControllerPtr,
    client: Arc<dyn engine::Controller>,
    volume: Volume,
) -> Box<dyn State> {
    match volume.state {
        VolumeState::Provisioning => Box::new(ProvisioningState {
            controller,
            client,
            volume,
        }),
        VolumeState::Ready => Box::new(ReadyState {
            controller,
            client,
            volume,
        }),
        VolumeState::Deleting => Box::new(DeletingState {
            controller,
            client,
            volume,
        }),
        VolumeState::Failed => Box::new(FailedState {
            controller,
            client,
            volume,
        }),
    }
}
