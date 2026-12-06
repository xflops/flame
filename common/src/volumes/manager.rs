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

//! Shared durable CSI source publication. Callers own the lifecycle of consumers
//! and must stop them before retiring their owner's publication intents.

use super::{durable_directory, Node};

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::apis::{
    normalize_volume_name, validate_volume_mounts, validate_volume_name, Volume, VolumeMount,
    VolumeState,
};
use crate::FlameError;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

/// Durable source publication intent. Keep the original endpoint and target for
/// cleanup after an ambiguous Node RPC; resource and mount data use the shared
/// API models, including runtime destinations when the caller needs them.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Publication {
    pub volume: Volume,
    endpoint: String,
    pub mount: VolumeMount,
}

impl Publication {
    pub fn source(&self) -> Result<&Path, FlameError> {
        self.mount
            .source
            .as_deref()
            .map(Path::new)
            .ok_or_else(|| storage("publication is missing its source"))
    }
}

/// The publication owner is the journal filename and in-memory map key.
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
}

fn storage(error: impl std::fmt::Display) -> FlameError {
    FlameError::Storage(format!("volume publication journal: {error}"))
}

impl VolumeManager {
    /// Open a manager without scanning other owners' journals.
    pub async fn open(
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
        Ok(Self {
            root,
            endpoints: endpoints.clone(),
            journals: Mutex::new(HashMap::new()),
            nodes: Mutex::new(HashMap::new()),
        })
    }

    /// Use a caller-supplied Node implementation for an endpoint.
    pub fn with_node(self, endpoint: &str, node: Arc<dyn Node>) -> Result<Self, FlameError> {
        // Validate the transport address without probing or contacting a plugin.
        super::connect(endpoint)?;
        self.nodes
            .lock()
            .map_err(storage)?
            .insert(endpoint.into(), node);
        Ok(self)
    }

    /// Startup only: load all publication intents before stopping their consumers.
    pub async fn prepare(
        root: &Path,
        endpoints: &HashMap<String, String>,
    ) -> Result<Self, FlameError> {
        let manager = Self::open(root, endpoints).await?;
        for file in fs::read_dir(manager.root.join("journals")).map_err(storage)? {
            let file = file.map_err(storage)?;
            if file.path().extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let owner = file
                .path()
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| storage("invalid journal filename"))?
                .to_string();
            let shared = manager.journal(&owner)?;
            let empty = {
                let journal = shared.lock().await;
                journal.is_empty()
            };
            if empty {
                // A crash may interrupt final removal after [] was persisted.
                // There are no remaining publications or consumers to stop.
                manager.unpublish(&owner).await?;
            }
        }
        Ok(manager)
    }

    /// Startup cleanup: stop each journal's consumers before unpublishing its
    /// sources. Failure leaves the remaining intents available for the next run.
    pub async fn cleanup<F, Fut>(&self, mut stop_consumers: F) -> Result<(), FlameError>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<(), FlameError>>,
    {
        let owners: Vec<_> = {
            self.journals
                .lock()
                .map_err(storage)?
                .keys()
                .cloned()
                .collect()
        };
        for owner in owners {
            stop_consumers(owner.clone()).await?;
            self.unpublish(&owner).await?;
        }
        Ok(())
    }

    fn journal(&self, id: &str) -> Result<Arc<AsyncMutex<Journal>>, FlameError> {
        validate_volume_name(id)?;
        let mut journals = self.journals.lock().map_err(storage)?;
        if let Some(journal) = journals.get(id) {
            return Ok(journal.clone());
        }
        let path = self.root.join("journals").join(format!("{id}.json"));
        let journal: Journal = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(storage)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(storage(error)),
        };
        let mut ids = HashSet::new();
        for entry in &journal {
            entry.volume.validate()?;
            let expected = self.root.join("targets").join(id).join(entry.volume.name());
            if normalize_volume_name(entry.volume.name())? != entry.volume.name()
                || entry.source()? != expected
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
        let shared = Arc::new(AsyncMutex::new(journal));
        journals.insert(id.into(), shared.clone());
        Ok(shared)
    }

    fn is_current(
        &self,
        owner: &str,
        shared: &Arc<AsyncMutex<Journal>>,
    ) -> Result<bool, FlameError> {
        Ok(self
            .journals
            .lock()
            .map_err(storage)?
            .get(owner)
            .is_some_and(|current| Arc::ptr_eq(current, shared)))
    }

    fn persist(&self, owner: &str, journal: &Journal) -> Result<(), FlameError> {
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
            fs::rename(&temp, directory.join(format!("{}.json", owner))).map_err(storage)?;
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
        let mut nodes = self.nodes.lock().map_err(storage)?;
        if let Some(node) = nodes.get(endpoint) {
            return Ok(node.clone());
        }
        let node = super::connect(endpoint)?;
        nodes.insert(endpoint.into(), node.clone());
        Ok(node)
    }

    /// Publish one volume for local file access without a runtime destination.
    /// The caller's owner identity keeps independent lifetimes and cleanup isolated.
    pub async fn publish_local(
        &self,
        owner: &str,
        volume: &Volume,
    ) -> Result<Publication, FlameError> {
        validate_volume_name(owner)?;
        let target = self.root.join("targets").join(owner).join(volume.name());
        let mount_path = target
            .to_str()
            .ok_or_else(|| FlameError::InvalidConfig("CSI source must be UTF-8".into()))?
            .to_owned();
        let mounts = HashMap::from([(
            volume.name().to_owned(),
            VolumeMount {
                mount_path,
                read_only: volume.attributes.read_only,
                source: None,
            },
        )]);
        self.publish(owner, std::slice::from_ref(volume), &mounts)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| FlameError::Internal("local publication is missing".into()))
    }

    /// Resolve and durably record a fixed binding before any Node RPC.
    /// A failed response retains the same intent for replay and cleanup.
    pub async fn publish(
        &self,
        owner: &str,
        volumes: &[Volume],
        mounts: &HashMap<String, VolumeMount>,
    ) -> Result<Vec<Publication>, FlameError> {
        validate_volume_name(owner)?;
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
                        "no CSI Node endpoint configured for <{}>",
                        volume.attributes.driver
                    ))
                })?
                .clone();
            self.node(&endpoint)?;
            let target = self.root.join("targets").join(owner).join(name);
            let source = target
                .to_str()
                .ok_or_else(|| FlameError::InvalidConfig("CSI source must be UTF-8".into()))?;
            requested.push(Publication {
                volume,
                endpoint,
                mount: VolumeMount {
                    source: Some(source.into()),
                    ..mount.clone()
                },
            });
        }
        loop {
            let shared = self.journal(owner)?;
            let mut journal = shared.lock().await;
            if !self.is_current(owner, &shared)? {
                continue;
            }
            if !journal.is_empty() && *journal != requested {
                return Err(FlameError::InvalidState(
                    "owner still has a different pending volume binding".into(),
                ));
            }
            if requested.is_empty() {
                return Ok(Vec::new());
            }
            // Publish every intent together, before the first potentially ambiguous RPC.
            *journal = requested;
            self.persist(owner, &journal)?;
            for entry in journal.iter() {
                let source = entry.source()?;
                fs::create_dir_all(source.parent().expect("source has parent")).map_err(storage)?;
                self.node(&entry.endpoint)?
                    .publish(&entry.volume, source, entry.mount.read_only)
                    .await?;
            }
            return Ok(journal.clone());
        }
    }

    /// Caller must first quiesce every consumer of this owner's sources.
    /// Each success is durably removed; failures keep the remaining intents.
    pub async fn unpublish(&self, owner: &str) -> Result<(), FlameError> {
        loop {
            let shared = self.journal(owner)?;
            let mut journal = shared.lock().await;
            if !self.is_current(owner, &shared)? {
                continue;
            }
            while let Some(entry) = journal.last().cloned() {
                let source = entry.source()?;
                self.node(&entry.endpoint)?
                    .unpublish(&entry.volume, source)
                    .await?;
                // Never recursively remove a source: doing so can delete volume data.
                match fs::remove_dir(source) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(storage(error)),
                }
                let mut updated = journal.clone();
                updated.pop();
                self.persist(owner, &updated)?;
                *journal = updated;
            }
            let targets = self.root.join("targets");
            // Only remove an empty owner directory, never volume data recursively.
            match fs::remove_dir(targets.join(owner)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage(error)),
            }
            File::open(&targets)
                .and_then(|directory| directory.sync_all())
                .map_err(storage)?;

            // Keep the empty journal until target-directory removal is durable.
            let journals = self.root.join("journals");
            match fs::remove_file(journals.join(format!("{owner}.json"))) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage(error)),
            }
            File::open(&journals)
                .and_then(|directory| directory.sync_all())
                .map_err(storage)?;
            self.journals.lock().map_err(storage)?.remove(owner);
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apis::VolumeAttributes;
    use async_trait::async_trait;

    struct LocalNode {
        root: PathBuf,
    }

    #[async_trait]
    impl Node for LocalNode {
        async fn publish(
            &self,
            volume: &Volume,
            target: &Path,
            read_only: bool,
        ) -> Result<(), FlameError> {
            let owner = target
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap();
            let journal: Journal = serde_json::from_slice(&fs::read(
                self.root.join("journals").join(format!("{owner}.json")),
            )?)
            .unwrap();
            assert_eq!(journal.len(), 1);
            assert_eq!(journal[0].volume, *volume);
            assert_eq!(journal[0].source().unwrap(), target);
            assert_eq!(journal[0].mount.mount_path, target.to_str().unwrap());
            assert_eq!(journal[0].mount.read_only, read_only);
            fs::create_dir_all(target)?;
            Ok(())
        }

        async fn unpublish(&self, _: &Volume, _: &Path) -> Result<(), FlameError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn local_publications_use_durable_sources_and_independent_owner_lifetimes() {
        for read_only in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let endpoints = HashMap::from([("nfs".into(), "unix:///unused/node.sock".into())]);
            let manager = VolumeManager::open(&root, &endpoints)
                .await
                .unwrap()
                .with_node(
                    "unix:///unused/node.sock",
                    Arc::new(LocalNode { root: root.clone() }),
                )
                .unwrap();
            let mut volume = Volume::new(VolumeAttributes {
                name: "workspace".into(),
                driver: "nfs".into(),
                parameters: HashMap::new(),
                capacity_bytes: None,
                read_only,
            });
            volume.state = VolumeState::Ready;
            volume.driver_name = Some("nfs.csi.k8s.io".into());
            volume.volume_handle = Some("backend".into());
            let first = manager.publish_local("cache-owner", &volume).await.unwrap();
            let other = manager.publish_local("other-owner", &volume).await.unwrap();
            assert_eq!(
                first.source().unwrap(),
                root.join("targets/cache-owner/workspace")
            );
            assert_eq!(
                first.mount.mount_path,
                first.source().unwrap().to_str().unwrap()
            );
            assert_eq!(first.mount.read_only, read_only);
            assert_ne!(first.source().unwrap(), other.source().unwrap());
            manager.unpublish("cache-owner").await.unwrap();
            assert!(!first.source().unwrap().exists());
            assert!(other.source().unwrap().exists());
            manager.unpublish("other-owner").await.unwrap();
            assert!(!other.source().unwrap().exists());
        }
    }

    #[tokio::test]
    async fn queued_operations_retry_evicted_owner_journals() {
        use std::future::Future;
        use std::task::Poll;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let endpoints = HashMap::from([("nfs".into(), "unix:///unused/node.sock".into())]);
        let manager = VolumeManager::open(&root, &endpoints)
            .await
            .unwrap()
            .with_node(
                "unix:///unused/node.sock",
                Arc::new(LocalNode { root: root.clone() }),
            )
            .unwrap();
        let mut volume = Volume::new(VolumeAttributes {
            name: "workspace".into(),
            driver: "nfs".into(),
            parameters: HashMap::new(),
            capacity_bytes: None,
            read_only: false,
        });
        volume.state = VolumeState::Ready;
        volume.driver_name = Some("nfs.csi.k8s.io".into());
        volume.volume_handle = Some("backend".into());
        manager.publish_local("cache-owner", &volume).await.unwrap();
        let stale = manager.journal("cache-owner").unwrap();
        let mut removing = std::pin::pin!(manager.unpublish("cache-owner"));
        let mut publishing = std::pin::pin!(manager.publish_local("cache-owner", &volume));
        {
            let _locked = stale.lock().await;
            std::future::poll_fn(|context| {
                assert!(removing.as_mut().poll(context).is_pending());
                assert!(publishing.as_mut().poll(context).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        removing.await.unwrap();
        assert!(manager.journals.lock().unwrap().is_empty());
        let republished = publishing.await.unwrap();
        let current = manager.journal("cache-owner").unwrap();
        assert!(!Arc::ptr_eq(&current, &stale));
        assert_eq!(
            current.lock().await.as_slice(),
            std::slice::from_ref(&republished)
        );
        assert!(republished.source().unwrap().exists());

        let mut first_cleanup = std::pin::pin!(manager.unpublish("cache-owner"));
        let mut queued_cleanup = std::pin::pin!(manager.unpublish("cache-owner"));
        {
            let _locked = current.lock().await;
            std::future::poll_fn(|context| {
                assert!(first_cleanup.as_mut().poll(context).is_pending());
                assert!(queued_cleanup.as_mut().poll(context).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        first_cleanup.await.unwrap();
        queued_cleanup.await.unwrap();
        assert!(manager.journals.lock().unwrap().is_empty());
        assert!(!republished.source().unwrap().exists());
    }
}
