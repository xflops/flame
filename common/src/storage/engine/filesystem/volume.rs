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

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use crate::apis::{normalize_volume_name, validate_volume_name, Volume};
use crate::FlameError;

use super::{poisoned, FilesystemEngine};

/// Immutable identity allows admission checks without locking other volumes.
pub(super) struct VolumeEntry {
    id: String,
    pub(super) lock: tokio::sync::RwLock<()>,
}

impl VolumeEntry {
    fn new(volume: &Volume) -> Self {
        Self {
            id: volume.id.clone(),
            lock: tokio::sync::RwLock::new(()),
        }
    }
}

fn storage_error(error: impl std::fmt::Display) -> FlameError {
    FlameError::Storage(format!("volume metadata: {error}"))
}

impl FilesystemEngine {
    pub(super) fn load_volumes(&self) -> Result<(), FlameError> {
        for volume in self.read_volumes()? {
            let mut entries = self.volumes.write().map_err(poisoned)?;
            if entries.values().any(|entry| entry.id == volume.id) {
                return Err(storage_error("duplicate volume identity"));
            }
            entries.insert(volume.name().into(), Arc::new(VolumeEntry::new(&volume)));
        }
        Ok(())
    }

    fn volume_entry(&self, name: &str) -> Result<Option<Arc<VolumeEntry>>, FlameError> {
        validate_volume_name(name)?;
        Ok(self.volumes.read().map_err(poisoned)?.get(name).cloned())
    }

    fn validate_volume_entry(
        &self,
        name: &str,
        entry: &Arc<VolumeEntry>,
    ) -> Result<(), FlameError> {
        if self
            .volumes
            .read()
            .map_err(poisoned)?
            .get(name)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            Ok(())
        } else {
            Err(FlameError::NotFound(format!("volume <{name}> was deleted")))
        }
    }

    fn remove_volume_entry(&self, name: &str, entry: &Arc<VolumeEntry>) -> Result<(), FlameError> {
        let mut entries = self.volumes.write().map_err(poisoned)?;
        if entries
            .get(name)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            entries.remove(name);
            Ok(())
        } else {
            Err(FlameError::NotFound(format!("volume <{name}> was deleted")))
        }
    }

    fn volume_path(&self, name: &str) -> PathBuf {
        self.base_path.join("volumes").join(format!("{name}.json"))
    }

    fn read_volume(&self, name: &str) -> Result<Option<Volume>, FlameError> {
        if normalize_volume_name(name)? != name {
            return Err(storage_error("volume metadata names must be lowercase"));
        }
        let bytes = match fs::read(self.volume_path(name)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error(error)),
        };
        let record: Volume = serde_json::from_slice(&bytes).map_err(storage_error)?;
        record.validate().map_err(storage_error)?;
        if record.name() != name {
            return Err(storage_error("record name does not match its filename"));
        }
        Ok(Some(record))
    }

    fn read_volumes(&self) -> Result<Vec<Volume>, FlameError> {
        let entries = match fs::read_dir(self.base_path.join("volumes")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(storage_error(error)),
        };
        let mut records = Vec::new();
        for entry in entries {
            let path = entry.map_err(storage_error)?.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| storage_error("invalid volume metadata filename"))?;
            if let Some(record) = self.read_volume(name)? {
                records.push(record);
            }
        }
        records.sort_by(|a, b| a.name().cmp(b.name()));
        Ok(records)
    }

    /// Persist small records durably without caching unconfirmed state in RAM.
    /// Engine access is single-writer, as for the existing filesystem metadata.
    fn write_volume(&self, record: &Volume) -> Result<(), FlameError> {
        let directory = self.base_path.join("volumes");
        fs::create_dir_all(&directory).map_err(storage_error)?;
        let temp = directory.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp)
                .map_err(storage_error)?;
            let bytes = serde_json::to_vec_pretty(record).map_err(storage_error)?;
            file.write_all(&bytes).map_err(storage_error)?;
            file.sync_all().map_err(storage_error)?;
            fs::rename(&temp, self.volume_path(record.name())).map_err(storage_error)?;
            File::open(&directory)
                .and_then(|directory| directory.sync_all())
                .map_err(storage_error)?;
            File::open(&self.base_path)
                .and_then(|directory| directory.sync_all())
                .map_err(storage_error)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    pub(super) async fn _create_volume(&self, record: &Volume) -> Result<Volume, FlameError> {
        let mut record = record.clone();
        record.attributes.name = normalize_volume_name(record.name())?;
        record.validate()?;
        if record.revision != 1 {
            return Err(FlameError::InvalidConfig(
                "new volume record must start at revision 1".into(),
            ));
        }
        let entry = Arc::new(VolumeEntry::new(&record));
        // A fresh entry is locked before publication, as for other entities.
        let _guard = entry.lock.try_write().map_err(storage_error)?;
        {
            let mut entries = self.volumes.write().map_err(poisoned)?;
            if entries.contains_key(record.name()) {
                return Err(FlameError::AlreadyExist(format!(
                    "volume <{}> already exists",
                    record.name()
                )));
            }
            if entries.values().any(|entry| entry.id == record.id) {
                return Err(FlameError::AlreadyExist(
                    "volume resource identity already exists".into(),
                ));
            }
            entries.insert(record.name().into(), entry.clone());
        }
        let result = self.write_volume(&record).map(|()| {
            let mut stored = record.clone();
            stored.events.clear();
            stored
        });
        // The directory is Flame-owned and the canonical name is reserved.
        // An existing path after a failed sync is this creation's publication.
        if result.is_err() {
            let published = match self.volume_path(record.name()).try_exists() {
                Ok(exists) => exists,
                Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => false,
                Err(_) => true,
            };
            if !published {
                self.remove_volume_entry(record.name(), &entry)?;
            }
        }
        result
    }

    pub(super) async fn _get_volume(&self, name: &str) -> Result<Option<Volume>, FlameError> {
        let name = normalize_volume_name(name)?;
        let Some(entry) = self.volume_entry(&name)? else {
            return Ok(None);
        };
        let _guard = entry.lock.read().await;
        self.validate_volume_entry(&name, &entry)?;
        self.read_volume(&name)
    }

    pub(super) async fn _find_volumes(&self) -> Result<Vec<Volume>, FlameError> {
        let mut names = self
            .volumes
            .read()
            .map_err(poisoned)?
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        names.sort();
        let mut volumes = Vec::new();
        for name in names {
            match self._get_volume(&name).await {
                Ok(Some(volume)) => volumes.push(volume),
                Ok(None) | Err(FlameError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(volumes)
    }

    pub(super) async fn _update_volume(&self, candidate: &Volume) -> Result<Volume, FlameError> {
        let mut candidate = candidate.clone();
        candidate.attributes.name = normalize_volume_name(candidate.name())?;
        candidate.validate()?;
        let entry = self.volume_entry(candidate.name())?.ok_or_else(|| {
            FlameError::NotFound(format!("volume <{}> not found", candidate.name()))
        })?;
        let _guard = entry.lock.write().await;
        self.validate_volume_entry(candidate.name(), &entry)?;
        let current = self.read_volume(candidate.name())?.ok_or_else(|| {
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
        let mut updated = candidate.clone();
        updated.events.clear();
        updated.revision = updated
            .revision
            .checked_add(1)
            .ok_or_else(|| FlameError::InvalidState("volume revision exhausted".into()))?;
        self.write_volume(&updated)?;
        Ok(updated)
    }

    pub(super) async fn _delete_volume(
        &self,
        name: &str,
        id: &str,
        revision: u64,
    ) -> Result<(), FlameError> {
        let name = normalize_volume_name(name)?;
        let entry = self
            .volume_entry(&name)?
            .ok_or_else(|| FlameError::NotFound(format!("volume <{name}> not found")))?;
        let _guard = entry.lock.write().await;
        self.validate_volume_entry(&name, &entry)?;
        let current = self
            .read_volume(&name)?
            .ok_or_else(|| FlameError::NotFound(format!("volume <{name}> not found")))?;
        if current.id != id || current.revision != revision {
            return Err(FlameError::VersionMismatch(
                "volume identity or revision changed".into(),
            ));
        }
        fs::remove_file(self.volume_path(&name)).map_err(storage_error)?;
        self.remove_volume_entry(&name, &entry)?;
        File::open(self.base_path.join("volumes"))
            .and_then(|directory| directory.sync_all())
            .map_err(storage_error)
    }
}
