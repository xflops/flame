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

use stdng::lock_ptr;

use crate::apis::{normalize_volume_name, Volume};
use crate::FlameError;

use super::NoneEngine;

impl NoneEngine {
    // Volume records are small, memory-only snapshots. One map lock makes name
    // and identity admission, revision checks and replacement atomic.
    pub(super) fn _create_volume(&self, record: &Volume) -> Result<Volume, FlameError> {
        let mut record = record.clone();
        record.attributes.name = normalize_volume_name(record.name())?;
        record.validate()?;
        if record.revision != 1 {
            return Err(FlameError::InvalidConfig(
                "new volume record must start at revision 1".into(),
            ));
        }
        record.events.clear();
        let mut volumes = lock_ptr!(self.volumes)?;
        if volumes.contains_key(record.name()) {
            return Err(FlameError::AlreadyExist(format!(
                "volume <{}> already exists",
                record.name()
            )));
        }
        if volumes.values().any(|current| current.id == record.id) {
            return Err(FlameError::AlreadyExist(
                "volume resource identity already exists".into(),
            ));
        }
        volumes.insert(record.name().into(), record.clone());
        Ok(record)
    }

    pub(super) fn _get_volume(&self, name: &str) -> Result<Option<Volume>, FlameError> {
        let name = normalize_volume_name(name)?;
        Ok(lock_ptr!(self.volumes)?.get(&name).cloned())
    }

    pub(super) fn _update_volume(&self, candidate: &Volume) -> Result<Volume, FlameError> {
        let mut candidate = candidate.clone();
        candidate.attributes.name = normalize_volume_name(candidate.name())?;
        candidate.validate()?;
        let mut volumes = lock_ptr!(self.volumes)?;
        let current = volumes.get(candidate.name()).ok_or_else(|| {
            FlameError::NotFound(format!("volume <{}> not found", candidate.name()))
        })?;
        if current.id != candidate.id || current.revision != candidate.revision {
            return Err(FlameError::VersionMismatch(
                "volume identity or revision changed".into(),
            ));
        }
        if current.attributes != candidate.attributes
            || current
                .driver_name
                .as_ref()
                .is_some_and(|name| Some(name) != candidate.driver_name.as_ref())
            || current
                .volume_handle
                .as_ref()
                .is_some_and(|handle| Some(handle) != candidate.volume_handle.as_ref())
            || (current.volume_handle.is_some()
                && (current.volume_context != candidate.volume_context
                    || current.capacity_bytes != candidate.capacity_bytes))
        {
            return Err(FlameError::InvalidConfig(
                "volume attributes and resolved backend information are immutable".into(),
            ));
        }
        candidate.events.clear();
        candidate.revision = candidate
            .revision
            .checked_add(1)
            .ok_or_else(|| FlameError::InvalidState("volume revision exhausted".into()))?;
        volumes.insert(candidate.name().into(), candidate.clone());
        Ok(candidate)
    }

    pub(super) fn _delete_volume(
        &self,
        name: &str,
        id: &str,
        revision: u64,
    ) -> Result<(), FlameError> {
        let name = normalize_volume_name(name)?;
        let mut volumes = lock_ptr!(self.volumes)?;
        let Some(current) = volumes.get(&name) else {
            return Ok(());
        };
        if current.id != id || current.revision != revision {
            return Err(FlameError::VersionMismatch(
                "volume identity or revision changed".into(),
            ));
        }
        volumes.remove(&name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apis::VolumeAttributes;

    #[tokio::test]
    async fn revision_exhaustion_does_not_change_the_record() {
        let engine = NoneEngine::empty();
        let mut volume = Volume::new(VolumeAttributes {
            name: "workspace".into(),
            driver: "nfs".into(),
            parameters: Default::default(),
            capacity_bytes: None,
            read_only: false,
        });
        volume.revision = u64::MAX;
        {
            let mut volumes = lock_ptr!(engine.volumes).unwrap();
            volumes.insert(volume.name().into(), volume.clone());
        }
        assert!(matches!(
            engine._update_volume(&volume),
            Err(FlameError::InvalidState(_))
        ));
        assert_eq!(engine._get_volume(volume.name()).unwrap(), Some(volume));
    }
}
