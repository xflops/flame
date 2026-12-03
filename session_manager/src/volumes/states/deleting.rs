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
use common::apis::{Volume, VolumeState};
use common::FlameError;

use super::super::engine;
use crate::controller::ControllerPtr;

use super::State;

pub struct DeletingState {
    pub(super) controller: ControllerPtr,
    pub(super) client: Arc<dyn engine::Controller>,
    pub(super) volume: Volume,
}

#[async_trait]
impl State for DeletingState {
    fn controller(&self) -> &ControllerPtr {
        &self.controller
    }

    fn client(&self) -> &Arc<dyn engine::Controller> {
        &self.client
    }

    fn volume(&self) -> &Volume {
        &self.volume
    }

    async fn execute(&mut self) -> Result<Volume, FlameError> {
        let result = async {
            let stored = self.current().await?;
            if stored.state != VolumeState::Deleting {
                return Ok(stored);
            }
            // Reconfirm the durable deletion commit before every backend attempt,
            // including retry after an uncertain metadata write.
            let volume = self
                .controller
                .update_volume_state(&stored, VolumeState::Deleting)
                .await?;
            // Identity is persisted before every CreateVolume side effect.
            // Without it, this request has never allocated backend storage.
            if volume.driver_name.is_none() && volume.volume_handle.is_none() {
                self.controller.delete_volume(volume.id()).await?;
                return Ok(volume);
            }
            let volume = if volume.volume_handle.is_none() {
                let provisioned = self.client.recover(&volume).await?;
                let mut recovered = self.current().await?;
                if provisioned.driver_name.is_none()
                    || recovered.driver_name != provisioned.driver_name
                    || provisioned
                        .volume_handle
                        .as_ref()
                        .is_none_or(String::is_empty)
                {
                    return Err(FlameError::InvalidState(
                        "CSI returned inconsistent recovery identity".into(),
                    ));
                }
                recovered.driver_name = provisioned.driver_name;
                recovered.volume_handle = provisioned.volume_handle;
                recovered.volume_context = provisioned.volume_context;
                recovered.capacity_bytes = provisioned.capacity_bytes;
                self.controller.update_volume(&recovered).await?
            } else {
                volume
            };
            self.client.delete(&volume).await?;
            self.controller.delete_volume(volume.id()).await?;
            Ok(volume)
        }
        .await;
        if let Err(error) = &result {
            self.failure(2002, "delete", error).await;
        }
        result
    }
}
