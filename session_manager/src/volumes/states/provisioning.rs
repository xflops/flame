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

pub struct ProvisioningState {
    pub(super) controller: ControllerPtr,
    pub(super) client: Arc<dyn engine::Controller>,
    pub(super) volume: Volume,
}

#[async_trait]
impl State for ProvisioningState {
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
            let volume = self.identify(self.volume.clone()).await?;
            let provisioned = self.client.provision(&volume).await?;
            let mut current = self.current().await?;
            if provisioned.driver_name.is_none()
                || current.driver_name != provisioned.driver_name
                || provisioned
                    .volume_handle
                    .as_ref()
                    .is_none_or(String::is_empty)
                || provisioned.capacity_bytes == Some(0)
            {
                return Err(FlameError::InvalidState(
                    "CSI returned inconsistent volume identity or capacity".into(),
                ));
            }
            current.driver_name = provisioned.driver_name;
            current.volume_handle = provisioned.volume_handle;
            current.volume_context = provisioned.volume_context;
            current.capacity_bytes = provisioned.capacity_bytes;
            // Delete requests may arrive while CreateVolume is in flight.
            // Preserve that intent while retaining the handle needed for cleanup.
            if current.state != VolumeState::Deleting {
                current.state = VolumeState::Ready;
            }
            self.controller.update_volume(&current).await
        }
        .await;
        if let Err(error) = &result {
            self.failure(2001, "provision", error).await;
        }
        result
    }
}
