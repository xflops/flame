/*
Copyright 2026 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

//! Worker-local CSI publications. Destinations belong to the runtime adapter;
//! this module owns only source targets. An executor's independent target is
//! never unpublished until its adapter confirms all destination mounts are gone.

pub mod engine;
pub use engine::discover;
use engine::Node;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(test)]
use async_trait::async_trait;
use common::apis::{
    normalize_volume_name, validate_volume_mounts, validate_volume_name, Volume, VolumeMount,
    VolumeState,
};
use common::FlameError;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

/// Durable publication intent, also used to install a mount in the retained
/// service namespace. Keep the original endpoint and target for cleanup after
/// an ambiguous Node RPC; resource and mount data use the shared API models.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Publication {
    pub volume: Volume,
    endpoint: String,
    pub target: PathBuf,
    pub mount: VolumeMount,
}

/// The executor identity is the journal filename and in-memory map key.
type Journal = Vec<Publication>;

pub fn root() -> PathBuf {
    std::env::var_os("FLAME_VOLUME_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/flame/volumes"))
}

pub struct VolumeManager {
    root: PathBuf,
    endpoints: HashMap<String, String>,
    journals: Mutex<HashMap<String, Arc<AsyncMutex<Journal>>>>,
    nodes: Mutex<HashMap<String, Arc<dyn Node>>>,
    #[cfg(test)]
    test_node: Option<Arc<dyn Node>>,
}

fn storage(error: impl std::fmt::Display) -> FlameError {
    FlameError::Storage(format!("worker volume journal: {error}"))
}

/// Persist each newly created directory entry, including a configured root
/// whose parent directories did not exist before this process started.
fn durable_directory(path: &Path) -> Result<(), FlameError> {
    let mut missing = Vec::new();
    let mut ancestor = path;
    while !ancestor.try_exists().map_err(storage)? {
        missing.push(ancestor.to_path_buf());
        ancestor = ancestor
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
    }
    fs::create_dir_all(path).map_err(storage)?;
    for directory in missing.into_iter().rev() {
        let parent = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(storage)?;
    }
    Ok(())
}

impl VolumeManager {
    /// Load intents without touching any mounts. Startup must first stop old
    /// runtimes and remove their destinations, then call cleanup for each ID.
    /// Unpublishing here could detach storage still used by an old process.
    pub async fn prepare(
        root: &Path,
        endpoints: &HashMap<String, String>,
    ) -> Result<Self, FlameError> {
        durable_directory(root)?;
        let root = fs::canonicalize(root).map_err(storage)?;
        durable_directory(&root.join("journals"))?;
        durable_directory(&root.join("targets"))?;
        File::open(&root)
            .and_then(|directory| directory.sync_all())
            .map_err(storage)?;
        if let Some(parent) = root.parent() {
            File::open(parent)
                .and_then(|directory| directory.sync_all())
                .map_err(storage)?;
        }
        let mut journals = HashMap::new();
        for file in fs::read_dir(root.join("journals")).map_err(storage)? {
            let file = file.map_err(storage)?;
            if file.path().extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let executor_id = file
                .path()
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| storage("invalid journal filename"))?
                .to_string();
            validate_volume_name(&executor_id)?;
            let journal: Journal = serde_json::from_slice(&fs::read(file.path()).map_err(storage)?)
                .map_err(storage)?;
            let mut ids = HashSet::new();
            for entry in &journal {
                entry.volume.validate()?;
                let expected = root
                    .join("targets")
                    .join(&executor_id)
                    .join(entry.volume.name());
                if normalize_volume_name(entry.volume.name())? != entry.volume.name()
                    || entry.target != expected
                    || !ids.insert(entry.volume.name())
                {
                    return Err(storage("invalid or duplicate publication target"));
                }
            }
            validate_volume_mounts(
                &journal
                    .iter()
                    .map(|entry| (entry.volume.name().to_string(), entry.mount.clone()))
                    .collect(),
            )?;
            if !journal.is_empty() {
                journals.insert(executor_id, Arc::new(AsyncMutex::new(journal)));
            }
        }
        Ok(Self {
            root,
            endpoints: endpoints.clone(),
            journals: Mutex::new(journals),
            nodes: Mutex::new(HashMap::new()),
            #[cfg(test)]
            test_node: None,
        })
    }

    pub fn pending_executors(&self) -> Result<Vec<String>, FlameError> {
        Ok(self
            .journals
            .lock()
            .map_err(storage)?
            .keys()
            .cloned()
            .collect())
    }

    fn journal(&self, id: &str) -> Result<Arc<AsyncMutex<Journal>>, FlameError> {
        validate_volume_name(id)?;
        Ok(self
            .journals
            .lock()
            .map_err(storage)?
            .entry(id.into())
            .or_insert_with(|| Arc::new(AsyncMutex::new(Vec::new())))
            .clone())
    }

    fn persist(&self, executor_id: &str, journal: &Journal) -> Result<(), FlameError> {
        let directory = self.root.join("journals");
        let temp = directory.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp)
                .map_err(storage)?;
            file.write_all(&serde_json::to_vec(journal).map_err(storage)?)
                .map_err(storage)?;
            file.sync_all().map_err(storage)?;
            fs::rename(&temp, directory.join(format!("{}.json", executor_id))).map_err(storage)?;
            File::open(&directory)
                .and_then(|file| file.sync_all())
                .map_err(storage)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    fn node(&self, endpoint: &str) -> Result<Arc<dyn Node>, FlameError> {
        #[cfg(test)]
        if let Some(node) = &self.test_node {
            return Ok(node.clone());
        }
        let mut nodes = self.nodes.lock().map_err(storage)?;
        if let Some(node) = nodes.get(endpoint) {
            return Ok(node.clone());
        }
        let node = engine::connect(endpoint)?;
        nodes.insert(endpoint.into(), node.clone());
        Ok(node)
    }

    /// Publish a fixed binding. Repeated identical calls replay CSI's idempotent
    /// request; a changed binding requires confirmed cleanup first.
    pub async fn publish(
        &self,
        executor_id: &str,
        volumes: &[Volume],
        mounts: &HashMap<String, VolumeMount>,
    ) -> Result<Vec<Publication>, FlameError> {
        validate_volume_name(executor_id)?;
        validate_volume_mounts(mounts)?;
        let mut requested = Vec::new();
        let mut names = mounts.keys().collect::<Vec<_>>();
        names.sort();
        for name in names {
            if normalize_volume_name(name)? != *name {
                return Err(FlameError::InvalidConfig(
                    "mount names must be canonical".into(),
                ));
            }
            let mount = &mounts[name];
            let mut volume = volumes
                .iter()
                .find(|volume| volume.name() == name)
                .ok_or_else(|| FlameError::NotFound(format!("resolved volume <{name}>")))?
                .clone();
            volume.validate()?;
            if volume.state != VolumeState::Ready
                || (volume.attributes.read_only && !mount.read_only)
            {
                return Err(FlameError::InvalidState(format!(
                    "volume <{name}> is not ready for requested access"
                )));
            }
            volume.events.clear();
            let endpoint = self
                .endpoints
                .get(&volume.attributes.driver)
                .ok_or_else(|| {
                    FlameError::InvalidConfig(format!(
                        "worker has no CSI Node endpoint for <{}>",
                        volume.attributes.driver
                    ))
                })?
                .clone();
            self.node(&endpoint)?;
            requested.push(Publication {
                volume,
                endpoint,
                target: self.root.join("targets").join(executor_id).join(name),
                mount: mount.clone(),
            });
        }
        let shared = self.journal(executor_id)?;
        let mut journal = shared.lock().await;
        if !journal.is_empty() && *journal != requested {
            return Err(FlameError::InvalidState(
                "executor still has a different pending volume binding".into(),
            ));
        }
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        // Publish every intent together, before the first potentially ambiguous RPC.
        *journal = requested;
        self.persist(executor_id, &journal)?;
        for entry in journal.iter() {
            fs::create_dir_all(entry.target.parent().expect("target has parent"))
                .map_err(storage)?;
            self.node(&entry.endpoint)?
                .publish(&entry.volume, &entry.target, entry.mount.read_only)
                .await?;
        }
        Ok(journal.clone())
    }

    /// Caller must first quiesce the service and remove all destination mounts.
    /// Each success is durably removed; failures keep the remaining intents.
    pub async fn cleanup(&self, executor_id: &str) -> Result<(), FlameError> {
        let shared = self.journal(executor_id)?;
        let mut journal = shared.lock().await;
        while let Some(entry) = journal.last().cloned() {
            self.node(&entry.endpoint)?
                .unpublish(&entry.volume, &entry.target)
                .await?;
            // Never recursively remove a target: doing so can delete volume data.
            match fs::remove_dir(&entry.target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage(error)),
            }
            let mut updated = journal.clone();
            updated.pop();
            self.persist(executor_id, &updated)?;
            *journal = updated;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
