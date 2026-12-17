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
        let (entry, _guard) = self.lock_volume(&name).await?;
        Ok(entry.ptr.clone())
    }

    /// Lock the current entry for a canonical name.
    async fn lock_volume(
        &self,
        name: &str,
    ) -> Result<(Arc<VolumeEntry>, tokio::sync::OwnedMutexGuard<VolumePtr>), FlameError> {
        let entry = self
            .volumes
            .lock()
            .await
            .get(name)
            .cloned()
            .ok_or_else(|| FlameError::NotFound(format!("volume <{name}> not found")))?;
        let guard = entry.lock.clone().lock_owned().await;
        let volumes = self.volumes.lock().await;
        ensure!(
            volumes
                .get(name)
                .is_some_and(|current| Arc::ptr_eq(current, &entry)),
            FlameError::NotFound(format!("volume <{name}> was removed or replaced"))
        )?;
        Ok((entry, guard))
    }

    pub(super) fn cache_volume(
        volumes: &mut HashMap<String, Arc<VolumeEntry>>,
        mut volume: Volume,
    ) -> Result<(), FlameError> {
        volume.events.clear();
        if let Some(entry) = volumes.get(volume.name()) {
            let mut current = lock_ptr!(entry.ptr)?;
            if current.id == volume.id {
                if current.state == VolumeState::Deleting {
                    volume.state = VolumeState::Deleting;
                }
                *current = volume;
                return Ok(());
            }
        }
        volumes.insert(
            volume.name().to_string(),
            Arc::new(VolumeEntry::new(stdng::new_ptr(volume))),
        );
        Ok(())
    }

    /// Atomically accept a new request or return its existing immutable identity.
    pub async fn create_volume(&self, volume: &Volume) -> Result<Volume, FlameError> {
        ensure!(
            volume.attributes.parameters.is_empty(),
            FlameError::InvalidConfig("unsupported volume experimental options".into())
        )?;
        let mut proposed = volume.clone();
        proposed.attributes.name = normalize_volume_name(volume.name())?;
        let entry = {
            let mut volumes = self.volumes.lock().await;
            if !volumes.contains_key(proposed.name()) {
                if let Some(stored) = self.engine.get_volume(proposed.name()).await? {
                    Self::cache_volume(&mut volumes, stored.clone())?;
                    self.setup_volume_events(&stored).await;
                }
            }
            if !volumes.contains_key(proposed.name()) {
                let mut initial = proposed.clone();
                if initial.attributes.driver.is_empty() {
                    initial.attributes.driver = self
                        .context
                        .cluster
                        .volumes
                        .iter()
                        .next()
                        .map(|(alias, _)| alias.clone())
                        .ok_or_else(|| {
                            FlameError::InvalidConfig("no volume drivers configured".into())
                        })?;
                }
                initial.validate()?;
                initial.parameters = self
                    .context
                    .cluster
                    .volumes
                    .get(&initial.attributes.driver)
                    .map(|driver| driver.parameters.clone())
                    .unwrap_or_default();
                match self._create_volume(&initial, &mut volumes).await {
                    Ok(volume) => return Ok(volume),
                    // An uncertain earlier creation may have committed. The
                    // targeted update in _create_volume recovers its identity.
                    Err(FlameError::AlreadyExist(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            volumes.get(proposed.name()).cloned().ok_or_else(|| {
                FlameError::AlreadyExist(format!("volume <{}> already exists", proposed.name()))
            })?
        };
        let _guard = entry.lock.lock().await;
        let volumes = self.volumes.lock().await;
        ensure!(
            volumes
                .get(proposed.name())
                .is_some_and(|current| Arc::ptr_eq(current, &entry)),
            FlameError::NotFound(format!(
                "volume <{}> was removed or replaced",
                proposed.name()
            ))
        )?;
        let current = { lock_ptr!(entry.ptr)?.clone() };
        if proposed.attributes.driver.is_empty() {
            proposed.attributes.driver = current.attributes.driver.clone();
        }
        proposed.validate()?;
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
        volumes: &mut HashMap<String, Arc<VolumeEntry>>,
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
        let keys = self
            .volumes
            .lock()
            .await
            .keys()
            .filter(|name| names.as_ref().is_none_or(|names| names.contains(*name)))
            .cloned()
            .collect::<Vec<_>>();
        let mut volumes = Vec::with_capacity(keys.len());
        for name in keys {
            match self.get_volume_ptr(&name).await {
                Ok(shared) => volumes.push(lock_ptr!(shared)?.clone()),
                Err(FlameError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            }
        }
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
        let name = normalize_volume_name(volume.name())?;
        let entry = {
            let mut volumes = self.volumes.lock().await;
            match volumes.get(&name) {
                Some(entry) => entry.clone(),
                None => return self._update_volume(volume, &mut volumes).await,
            }
        };
        let _guard = entry.lock.clone().lock_owned().await;
        self.update_volume_entry(volume, &name, &entry).await
    }

    /// Update an existing volume while its entry lock excludes same-name changes.
    async fn update_volume_entry(
        &self,
        volume: &Volume,
        name: &str,
        entry: &Arc<VolumeEntry>,
    ) -> Result<Volume, FlameError> {
        {
            let volumes = self.volumes.lock().await;
            ensure!(
                volumes
                    .get(name)
                    .is_some_and(|current| Arc::ptr_eq(current, entry)),
                FlameError::VersionMismatch("volume was replaced".into())
            )?;
            let mut current = lock_ptr!(entry.ptr)?;
            ensure!(
                current.id == volume.id,
                FlameError::VersionMismatch("volume was replaced".into())
            )?;
            ensure!(
                current.state != VolumeState::Deleting || volume.state == VolumeState::Deleting,
                FlameError::InvalidState("volume deletion cannot be reversed".into())
            )?;
            // Block new mount admission before a deletion commit can suspend.
            if volume.state == VolumeState::Deleting {
                current.state = VolumeState::Deleting;
            }
        }
        let result = self.engine.update_volume(volume).await;
        let recovered = match &result {
            Ok(stored) => Ok(Some(stored.clone())),
            Err(_) => self.engine.get_volume(name).await,
        };
        let mut volumes = self.volumes.lock().await;
        ensure!(
            volumes
                .get(name)
                .is_some_and(|current| Arc::ptr_eq(current, entry)),
            FlameError::VersionMismatch("volume was replaced".into())
        )?;
        match recovered {
            Ok(Some(stored)) => Self::cache_volume(&mut volumes, stored)?,
            Ok(None) => {
                if let Some(previous) = volumes.remove(name) {
                    let id = { lock_ptr!(previous.ptr)?.id.clone() };
                    event_result(
                        self.remove_events(EventScope::volume(id.clone())),
                        "remove",
                        &id,
                    );
                }
            }
            Err(read_error) => {
                tracing::warn!(%read_error, volume = %name, "failed to read volume after update error")
            }
        }
        result.map(|stored| self.volume_with_events(stored))
    }

    async fn _update_volume(
        &self,
        volume: &Volume,
        volumes: &mut HashMap<String, Arc<VolumeEntry>>,
    ) -> Result<Volume, FlameError> {
        let name = normalize_volume_name(volume.name())?;
        if let Some(entry) = volumes.get(&name) {
            let current = lock_ptr!(entry.ptr)?;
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
            if let Some(entry) = volumes.get(&name) {
                let mut current = lock_ptr!(entry.ptr)?;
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
                            let id = { lock_ptr!(previous.ptr)?.id.clone() };
                            event_result(
                                self.remove_events(EventScope::volume(id.clone())),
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
        let (name, entry) = {
            let volumes = self.volumes.lock().await;
            let mut found = None;
            for (candidate, entry) in volumes.iter() {
                if lock_ptr!(entry.ptr)?.id == id {
                    found = Some((candidate.clone(), entry.clone()));
                    break;
                }
            }
            match found {
                Some(found) => found,
                None => return self.engine.delete_volume(id).await,
            }
        };
        let _guard = entry.lock.clone().lock_owned().await;
        {
            let volumes = self.volumes.lock().await;
            if !volumes
                .get(&name)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                return self.engine.delete_volume(id).await;
            }
        }
        let result = self.engine.delete_volume(id).await;
        let recovered = if result.is_err() {
            Some(self.engine.get_volume(&name).await)
        } else {
            None
        };
        let mut volumes = self.volumes.lock().await;
        ensure!(
            volumes
                .get(&name)
                .is_some_and(|current| Arc::ptr_eq(current, &entry)),
            FlameError::VersionMismatch("volume was replaced".into())
        )?;
        if result.is_ok() {
            volumes.remove(&name);
            event_result(
                self.remove_events(EventScope::volume(id.to_string())),
                "remove",
                id,
            );
        } else if let Some(recovered) = recovered {
            match recovered {
                Ok(Some(stored)) => Self::cache_volume(&mut volumes, stored)?,
                Ok(None) => {
                    // A failed directory sync can follow successful unlink.
                    // Retire the actual affected resource, not the caller's ID.
                    if let Some(previous) = volumes.remove(&name) {
                        let id = { lock_ptr!(previous.ptr)?.id.clone() };
                        event_result(
                            self.remove_events(EventScope::volume(id.clone())),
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
        event_result(self.setup_events(scope.clone()), "create", &volume.id);
        // Metadata deletion can win before scope setup. Recheck afterwards so
        // delayed setup cannot leave events for an already deleted resource.
        match self.engine.get_volume(volume.name()).await {
            Ok(current)
                if current
                    .as_ref()
                    .is_none_or(|current| current.id != volume.id) =>
            {
                event_result(self.remove_events(scope), "remove", &volume.id);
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
            self.find_events(EventScope::from(&volume)),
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
        let (entry, _guard) = self.lock_volume(&name).await?;
        let current = lock_ptr!(entry.ptr)?.clone();
        ensure!(
            current.id == volume.id,
            FlameError::VersionMismatch("volume was replaced".into())
        )?;
        if let Some(sessions) = sessions.as_ref() {
            for shared in sessions.values() {
                let session = lock_ptr!(shared.ptr)?;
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
                    let executor = lock_ptr!(shared.ptr)?;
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
        self.update_volume_entry(&updated, &name, &entry).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apis::VolumeAttributes;

    fn volume(name: &str) -> Volume {
        Volume::new(VolumeAttributes {
            name: name.into(),
            driver: "nfs".into(),
            parameters: HashMap::new(),
            capacity_bytes: None,
            read_only: false,
        })
    }

    #[tokio::test]
    async fn unrelated_volume_update_does_not_wait_for_another_entry() {
        let mut context = FlameClusterContext::default();
        context.cluster.storage = crate::storage::tests::filesystem_url();
        let storage = new_ptr(&context).await.unwrap();
        let first = storage.create_volume(&volume("first")).await.unwrap();
        let second = storage.create_volume(&volume("second")).await.unwrap();
        let entry = storage
            .volumes
            .lock()
            .await
            .get(first.name())
            .unwrap()
            .clone();
        let mut blocked = Box::pin(storage.update_volume_state(&first, VolumeState::Failed));
        {
            let _guard = entry.lock.lock().await;
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(blocked.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            let updated = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                storage.update_volume_state(&second, VolumeState::Failed),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(updated.state, VolumeState::Failed);
        }
        assert_eq!(blocked.await.unwrap().state, VolumeState::Failed);
    }

    #[tokio::test]
    async fn delete_waits_for_same_volume_update() {
        let mut context = FlameClusterContext::default();
        context.cluster.storage = crate::storage::tests::filesystem_url();
        let storage = new_ptr(&context).await.unwrap();
        let volume = storage.create_volume(&volume("first")).await.unwrap();
        let entry = storage
            .volumes
            .lock()
            .await
            .get(volume.name())
            .unwrap()
            .clone();
        let mut deletion = Box::pin(storage.delete_volume(&volume.id));
        {
            let _guard = entry.lock.lock().await;
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(deletion.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            assert!(storage.volumes.lock().await.contains_key(volume.name()));
        }
        deletion.await.unwrap();
        assert!(storage.get_volume(volume.name()).await.unwrap().is_none());
    }
}
