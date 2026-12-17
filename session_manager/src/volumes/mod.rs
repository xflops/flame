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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::controller::ControllerPtr;
use common::apis::{Paging, Volume, VolumeFilter, VolumeState};
use common::FlameError;
use futures::{stream, StreamExt};
use tokio::sync::OnceCell;

mod engine;
mod states;

use self::engine::Controller;

/// The single lifecycle worker performs CSI calls for persisted volume intent.
/// Frontend requests only create records or request state transitions.
pub(crate) struct VolumeManager {
    controller: ControllerPtr,
    drivers: HashMap<String, OnceCell<Arc<dyn Controller>>>,
}

impl VolumeManager {
    pub(crate) fn new(controller: ControllerPtr) -> Self {
        let drivers = controller
            .storage()
            .context()
            .cluster
            .volumes
            .keys()
            .map(|name| (name.clone(), OnceCell::new()))
            .collect();
        Self {
            controller,
            drivers,
        }
    }

    #[cfg(test)]
    pub(crate) fn storage(&self) -> &common::storage::StoragePtr {
        self.controller.storage()
    }

    async fn driver(&self, volume: &Volume) -> Result<Arc<dyn Controller>, FlameError> {
        let driver = self.drivers.get(&volume.attributes.driver).ok_or_else(|| {
            FlameError::InvalidConfig(format!(
                "volume driver <{}> is not configured in cluster.volumes",
                volume.attributes.driver
            ))
        })?;
        // Retain one engine controller per configured driver for the manager's lifetime.
        // Constructing the engine only validates configuration; transport is lazy.
        driver
            .get_or_try_init(|| async {
                let config =
                    &self.controller.storage().context().cluster.volumes[&volume.attributes.driver];
                engine::connect(&config.endpoint)
            })
            .await
            .cloned()
    }

    async fn driver_failure(&self, volume: &Volume) -> Result<(), FlameError> {
        // Endpoint diagnostics may contain credentials; expose a safe event.
        self.controller
            .record_event(
                common::apis::EventScope::from(volume),
                common::apis::Event {
                    code: 2001,
                    message: Some("Volume driver initialization failed".into()),
                    creation_time: chrono::Utc::now(),
                },
            )
            .await?;
        if volume.state == VolumeState::Deleting {
            return Ok(());
        }
        self.controller
            .update_volume_state(volume, VolumeState::Failed)
            .await?;
        Ok(())
    }

    pub(crate) async fn reconcile_once(&self) -> Result<(), FlameError> {
        let mut number = 1;
        let mut attempted = HashSet::new();
        loop {
            let filter = VolumeFilter::new().with_paging(Paging::new().with_number(number)?);
            let volumes = self.controller.list_volumes(Some(&filter)).await?;
            let more = (volumes.paging.offset().saturating_add(volumes.len()) as u64)
                < volumes.paging.total().unwrap_or(0);
            let candidates = volumes
                .into_iter()
                .filter(|volume| volume.state != VolumeState::Ready)
                // Concurrent insertions must not retry an operation in this pass.
                .filter(|volume| attempted.insert(volume.id.clone()))
                .collect::<Vec<_>>();

            stream::iter(candidates)
                .map(|observed| async move {
                    let Some(current) = self.controller.get_volume(observed.name()).await? else {
                        return Ok(());
                    };
                    // A same-name replacement is a different operation.
                    if current.id != observed.id {
                        return Ok(());
                    }
                    let engine = match self.driver(&current).await {
                        Ok(engine) => engine,
                        Err(error) => {
                            self.driver_failure(&current).await?;
                            return Err(error);
                        }
                    };
                    let mut state = states::from(self.controller.clone(), engine, current);
                    state.execute().await.map(|_| ())
                })
                .buffer_unordered(16)
                .for_each(|result| async move {
                    if let Err(error) = result {
                        tracing::warn!(%error, "volume reconciliation deferred");
                    }
                })
                .await;

            // Deletions can shift unread offsets; the next pass resumes at page one.
            if !more {
                break;
            }
            number += 1;
        }
        Ok(())
    }

    pub(crate) async fn run(&self) -> Result<(), FlameError> {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = self.reconcile_once().await {
                tracing::warn!(%error, "volume reconciliation deferred");
            }
        }
    }
}

#[cfg(test)]
mod tests;
