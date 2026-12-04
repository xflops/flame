/*
Copyright 2025 The xflops Authors.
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

//! Session Manager volume metadata follows the shared resource-pointer pattern.

use super::*;
use crate::apis::{normalize_volume_name, Volume, VolumePtr, VolumeState};

impl Storage {
    pub async fn get_volume_ptr(&self, name: &str) -> Result<VolumePtr, FlameError> {
        let name = normalize_volume_name(name)?;
        self.volumes
            .lock()
            .await
            .get(&name)
            .cloned()
            .ok_or_else(|| FlameError::NotFound(format!("volume <{name}> not found")))
    }

    pub(super) fn cache_volume(
        volumes: &mut HashMap<String, VolumePtr>,
        mut volume: Volume,
    ) -> Result<(), FlameError> {
        volume.events.clear();
        if let Some(shared) = volumes.get(volume.name()) {
            let mut current = lock_ptr!(shared)?;
            if current.id == volume.id {
                if current.state == VolumeState::Deleting {
                    volume.state = VolumeState::Deleting;
                }
                *current = volume;
                return Ok(());
            }
        }
        volumes.insert(volume.name().to_string(), stdng::new_ptr(volume));
        Ok(())
    }

    /// Atomically accept a new request or return its existing immutable identity.
    pub async fn create_volume(&self, volume: &Volume) -> Result<Volume, FlameError> {
        let mut proposed = volume.clone();
        proposed.attributes.name = normalize_volume_name(volume.name())?;
        let mut volumes = self.volumes.lock().await;
        if !volumes.contains_key(proposed.name()) {
            match self._create_volume(&proposed, &mut volumes).await {
                Ok(volume) => return Ok(volume),
                // An uncertain earlier creation may have committed. The
                // targeted update in _create_volume recovers its identity.
                Err(FlameError::AlreadyExist(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let current = {
            let shared = volumes.get(proposed.name()).ok_or_else(|| {
                FlameError::AlreadyExist(format!("volume <{}> already exists", proposed.name()))
            })?;
            lock_ptr!(shared)?.clone()
        };
        ensure!(
            current.attributes == proposed.attributes,
            FlameError::AlreadyExist(format!(
                "volume <{}> already exists with different attributes",
                proposed.name()
            ))
        )?;
        ensure!(
            current.state != VolumeState::Deleting,
            FlameError::InvalidState(format!("volume <{}> is deleting", proposed.name()))
        )?;
        Ok(self.volume_with_events(current))
    }

    async fn _create_volume(
        &self,
        volume: &Volume,
        volumes: &mut HashMap<String, VolumePtr>,
    ) -> Result<Volume, FlameError> {
        let name = normalize_volume_name(volume.name())?;
        let stored = match self.engine.create_volume(volume).await {
            Ok(stored) => stored,
            Err(error) => {
                // Creation may have committed before the error was returned.
                // Recover only this name so a matching retry keeps its UUID.
                if let Ok(Some(stored)) = self.engine.get_volume(&name).await {
                    Self::cache_volume(volumes, stored.clone())?;
                    self.setup_volume_events(&stored).await;
                }
                return Err(error);
            }
        };
        Self::cache_volume(volumes, stored.clone())?;
        self.setup_volume_events(&stored).await;
        Ok(self.volume_with_events(stored))
    }

    pub async fn get_volume(&self, name: &str) -> Result<Option<Volume>, FlameError> {
        let shared = match self.get_volume_ptr(name).await {
            Ok(shared) => shared,
            Err(FlameError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let volume = { lock_ptr!(shared)?.clone() };
        Ok(Some(self.volume_with_events(volume)))
    }

    /// Find cached volumes with events, canonical-name filtering and optional paging.
    pub async fn find_volumes(
        &self,
        filter: Option<&crate::apis::VolumeFilter>,
    ) -> Result<Page<Volume>, FlameError> {
        let names = filter
            .map(crate::apis::VolumeFilter::canonical_names)
            .transpose()?
            .flatten();
        let shared = self
            .volumes
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut volumes = shared
            .into_iter()
            .map(|shared| {
                let volume = { lock_ptr!(shared)?.clone() };
                Ok(volume)
            })
            .collect::<Result<Vec<_>, FlameError>>()?;
        volumes.retain(|volume| {
            names
                .as_ref()
                .is_none_or(|names| names.contains(volume.name()))
        });
        volumes.sort_by(|left, right| left.name().cmp(right.name()));
        let page = paginate(volumes, filter.and_then(|filter| filter.paging))?;
        Ok(Page {
            items: page
                .items
                .into_iter()
                .map(|volume| self.volume_with_events(volume))
                .collect(),
            paging: page.paging,
        })
    }

    /// Filter and page cached volume metadata using the shared list contract.
    pub async fn list_volumes(
        &self,
        filter: Option<&crate::apis::VolumeFilter>,
    ) -> Result<Page<Volume>, FlameError> {
        self.find_volumes(filter).await
    }

    pub async fn update_volume(&self, volume: &Volume) -> Result<Volume, FlameError> {
        let mut volumes = self.volumes.lock().await;
        self._update_volume(volume, &mut volumes).await
    }

    async fn _update_volume(
        &self,
        volume: &Volume,
        volumes: &mut HashMap<String, VolumePtr>,
    ) -> Result<Volume, FlameError> {
        let name = normalize_volume_name(volume.name())?;
        if let Some(shared) = volumes.get(&name) {
            let current = lock_ptr!(shared)?;
            ensure!(
                current.id == volume.id,
                FlameError::VersionMismatch("volume was replaced".into())
            )?;
            ensure!(
                current.state != VolumeState::Deleting || volume.state == VolumeState::Deleting,
                FlameError::InvalidState("volume deletion cannot be reversed".into())
            )?;
        }
        // Like session suspension, publish a restrictive state before I/O so
        // uncertain durability cannot reopen admission after deletion begins.
        if volume.state == VolumeState::Deleting {
            if let Some(shared) = volumes.get(&name) {
                let mut current = lock_ptr!(shared)?;
                if current.id == volume.id {
                    current.state = VolumeState::Deleting;
                }
            }
        }
        match self.engine.update_volume(volume).await {
            Ok(stored) => {
                Self::cache_volume(volumes, stored.clone())?;
                Ok(self.volume_with_events(stored))
            }
            Err(error) => {
                match self.engine.get_volume(&name).await {
                    Ok(Some(stored)) => Self::cache_volume(volumes, stored)?,
                    Ok(None) => {
                        if let Some(previous) = volumes.remove(&name) {
                            let id = { lock_ptr!(previous)?.id.clone() };
                            event_result(
                                self.event_manager
                                    .remove_events(EventScope::volume(id.clone())),
                                "remove",
                                &id,
                            );
                        }
                    }
                    Err(read_error) => {
                        tracing::warn!(%read_error, volume = %name, "failed to read volume after update error")
                    }
                }
                Err(error)
            }
        }
    }

    pub async fn delete_volume(&self, id: &str) -> Result<(), FlameError> {
        let mut volumes = self.volumes.lock().await;
        let mut name = None;
        for (candidate, shared) in volumes.iter() {
            if lock_ptr!(shared)?.id == id {
                name = Some(candidate.clone());
                break;
            }
        }
        let result = self.engine.delete_volume(id).await;
        let Some(name) = name else {
            return result;
        };
        if result.is_ok() {
            volumes.remove(&name);
            event_result(
                self.event_manager
                    .remove_events(EventScope::volume(id.to_string())),
                "remove",
                id,
            );
        } else {
            match self.engine.get_volume(&name).await {
                Ok(Some(stored)) => Self::cache_volume(&mut volumes, stored)?,
                Ok(None) => {
                    // A failed directory sync can follow successful unlink.
                    // Retire the actual affected resource, not the caller's ID.
                    if let Some(previous) = volumes.remove(&name) {
                        let id = { lock_ptr!(previous)?.id.clone() };
                        event_result(
                            self.event_manager
                                .remove_events(EventScope::volume(id.clone())),
                            "remove",
                            &id,
                        );
                    }
                }
                Err(read_error) => {
                    tracing::warn!(%read_error, volume = %name, "failed to read volume after delete error")
                }
            }
        }
        result
    }

    pub(super) async fn setup_volume_events(&self, volume: &crate::apis::Volume) {
        let scope = EventScope::from(volume);
        event_result(
            self.event_manager.setup_events(scope.clone()),
            "create",
            &volume.id,
        );
        // Metadata deletion can win before scope setup. Recheck afterwards so
        // delayed setup cannot leave events for an already deleted resource.
        match self.engine.get_volume(volume.name()).await {
            Ok(current)
                if current
                    .as_ref()
                    .is_none_or(|current| current.id != volume.id) =>
            {
                event_result(
                    self.event_manager.remove_events(scope),
                    "remove",
                    &volume.id,
                );
            }
            Err(error) => tracing::error!(
                "Failed to verify event scope for volume <{}>: {error}",
                volume.id
            ),
            Ok(_) => {}
        }
    }

    fn volume_with_events(&self, mut volume: crate::apis::Volume) -> crate::apis::Volume {
        volume.events = event_result(
            self.event_manager.find_events(EventScope::from(&volume)),
            "read",
            &volume.id,
        );
        volume
    }

    /// Update one resource's state, preserving its immutable metadata. Deletion
    /// checks session use under sessions->volumes map order before committing.
    pub async fn update_volume_state(
        &self,
        volume: &Volume,
        state: VolumeState,
    ) -> Result<Volume, FlameError> {
        let name = normalize_volume_name(volume.name())?;
        let sessions = if state == VolumeState::Deleting {
            Some(self.sessions.lock().await)
        } else {
            None
        };
        let mut volumes = self.volumes.lock().await;
        let current = {
            let shared = volumes
                .get(&name)
                .ok_or_else(|| FlameError::NotFound(format!("volume <{name}> not found")))?;
            lock_ptr!(shared)?.clone()
        };
        ensure!(
            current.id == volume.id,
            FlameError::VersionMismatch("volume was replaced".into())
        )?;
        if let Some(sessions) = sessions.as_ref() {
            for shared in sessions.values() {
                let session = lock_ptr!(shared)?;
                ensure!(
                    session.is_closed() || !session.volumes.contains_key(current.name()),
                    FlameError::InvalidState(format!(
                        "volume <{}> is referenced by live session <{}>",
                        current.name(),
                        session.id
                    ))
                )?;
            }
            {
                let executors = lock_ptr!(self.executors)?;
                for shared in executors.values() {
                    let executor = lock_ptr!(shared)?;
                    ensure!(
                        !executor.volumes.contains_key(current.name()),
                        FlameError::InvalidState(format!(
                            "volume <{}> has unresolved executor <{}> mount use",
                            current.name(),
                            executor.id
                        ))
                    )?;
                }
            }
        }
        let mut updated = current;
        updated.state = state;
        self._update_volume(&updated, &mut volumes).await
    }
}
