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

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::apis::Event;
use crate::FlameError;

pub type VolumePtr = stdng::MutexPtr<Volume>;

/// One named volume's destination and optional worker-published source.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    /// Runtime-visible source, assigned by the worker after CSI publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub mount_path: String,
    #[serde(default)]
    pub read_only: bool,
}

/// Backend-independent request persisted before provisioning begins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeAttributes {
    pub name: String,
    /// Empty at creation selects the first configured HashMap entry (no ordering guarantee).
    #[serde(default)]
    pub driver: String,
    /// Reserved experimental options; these are not CSI provisioning parameters.
    #[serde(default)]
    pub parameters: HashMap<String, String>,
    #[serde(default)]
    pub capacity_bytes: Option<u64>,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    #[default]
    Provisioning,
    Ready,
    Deleting,
    Failed,
}

/// A named storage resource. Session mount locations belong to `VolumeMount`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    /// Internal identity prevents stale operations from affecting a recreated name.
    pub id: String,
    pub attributes: VolumeAttributes,
    /// FSM-only provisioning snapshot, persisted for CSI retries and deletion.
    /// Never populated from or exposed through the public Volume RPC.
    #[serde(default)]
    pub parameters: HashMap<String, String>,
    pub state: VolumeState,
    #[serde(default)]
    pub driver_name: Option<String>,
    #[serde(default)]
    pub volume_handle: Option<String>,
    #[serde(default)]
    pub volume_context: HashMap<String, String>,
    /// Actual provisioned capacity; requested capacity remains in attributes.
    #[serde(default)]
    pub capacity_bytes: Option<u64>,
    /// Read view populated through the event API, never volume metadata.
    #[serde(skip)]
    pub events: Vec<Event>,
}

impl Volume {
    pub fn new(mut attributes: VolumeAttributes) -> Self {
        attributes.name.make_ascii_lowercase();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            attributes,
            parameters: HashMap::new(),
            state: VolumeState::Provisioning,
            driver_name: None,
            volume_handle: None,
            volume_context: HashMap::new(),
            capacity_bytes: None,
            events: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.attributes.name
    }

    pub fn validate(&self) -> Result<(), FlameError> {
        validate_volume_name(self.name())?;
        validate_volume_name(&self.attributes.driver)?;
        if self.id.is_empty()
            || self.attributes.capacity_bytes == Some(0)
            || self.capacity_bytes == Some(0)
        {
            return Err(FlameError::InvalidConfig(
                "volume requires identity and positive capacity".into(),
            ));
        }
        if self.state == VolumeState::Ready
            && (self.volume_handle.as_ref().is_none_or(String::is_empty)
                || self.driver_name.as_ref().is_none_or(String::is_empty))
        {
            return Err(FlameError::InvalidConfig(
                "ready volume requires a backend handle and driver identity".into(),
            ));
        }
        Ok(())
    }
}

/// Resource names are ASCII components, leaving room for the `.json` suffix
/// within a filesystem filename of at most 255 bytes.
pub fn validate_volume_name(name: &str) -> Result<(), FlameError> {
    if name.is_empty()
        || name.len() > 250
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(FlameError::InvalidConfig(format!(
            "invalid volume name or driver alias <{name}>"
        )));
    }
    Ok(())
}

/// Volume names are case-insensitive; use this key for lookup and persistence.
pub fn normalize_volume_name(name: &str) -> Result<String, FlameError> {
    validate_volume_name(name)?;
    Ok(name.to_ascii_lowercase())
}

/// Normalize mount keys without silently choosing between aliases.
pub fn normalize_volume_mounts(
    mounts: HashMap<String, VolumeMount>,
) -> Result<HashMap<String, VolumeMount>, FlameError> {
    let mut normalized = HashMap::with_capacity(mounts.len());
    for (name, mount) in mounts {
        let name = normalize_volume_name(&name)?;
        if normalized.insert(name.clone(), mount).is_some() {
            return Err(FlameError::InvalidConfig(format!(
                "duplicate volume name <{name}> after normalization"
            )));
        }
    }
    validate_volume_mounts(&normalized)?;
    Ok(normalized)
}

/// Validate binding destinations before runtime side effects. Destinations must
/// be distinct absolute directories without traversal or nested mount ambiguity.
pub fn validate_volume_mounts(mounts: &HashMap<String, VolumeMount>) -> Result<(), FlameError> {
    use std::path::{Component, Path};
    let mut destinations = Vec::new();
    for mount in mounts.values() {
        let path = Path::new(&mount.mount_path);
        if !path.is_absolute()
            || path == Path::new("/")
            || path
                .components()
                .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
            || mount.mount_path.contains('\0')
            || mount
                .mount_path
                .split('/')
                .skip(1)
                .any(|component| matches!(component, "" | "." | ".."))
        {
            return Err(FlameError::InvalidConfig(
                "volume destination must be an absolute directory without traversal".into(),
            ));
        }
        if destinations
            .iter()
            .any(|other: &&Path| path.starts_with(other) || other.starts_with(path))
        {
            return Err(FlameError::InvalidConfig(
                "volume destinations must not overlap".into(),
            ));
        }
        destinations.push(path);
    }
    Ok(())
}

#[cfg(test)]
mod mount_tests {
    use super::*;

    #[test]
    fn binding_destinations_reject_traversal_root_and_overlaps() {
        for path in [
            "relative",
            "/",
            "/data/../other",
            "/data/./other",
            "/data/",
            "/data//other",
            "//data",
            "/data\0other",
        ] {
            let mounts = HashMap::from([(
                "data".into(),
                VolumeMount {
                    source: None,
                    mount_path: path.into(),
                    read_only: false,
                },
            )]);
            assert!(
                validate_volume_mounts(&mounts).is_err(),
                "accepted {path:?}"
            );
        }
        let mut mounts = HashMap::from([(
            "data".into(),
            VolumeMount {
                source: None,
                mount_path: "/data".into(),
                read_only: false,
            },
        )]);
        mounts.insert(
            "other".into(),
            VolumeMount {
                source: None,
                mount_path: "/data/nested".into(),
                read_only: true,
            },
        );
        assert!(validate_volume_mounts(&mounts).is_err());
        mounts.get_mut("other").unwrap().mount_path = "/output".into();
        validate_volume_mounts(&mounts).unwrap();
    }
}
