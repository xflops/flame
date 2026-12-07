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

//! CSI Node clients and durable source publications shared by local consumers.

use std::fs::{self, File};
use std::path::Path;
use std::sync::Arc;

use crate::apis::Volume;
use crate::FlameError;
use async_trait::async_trait;

mod csi;
mod manager;

pub use manager::{root, Publication, VolumeManager};

pub fn connect(endpoint: &str) -> Result<Arc<dyn Node>, FlameError> {
    Ok(Arc::new(csi::CsiNode::new(endpoint)?))
}

#[async_trait]
pub trait Node: Send + Sync {
    async fn publish(
        &self,
        volume: &Volume,
        target: &Path,
        read_only: bool,
    ) -> Result<(), FlameError>;
    async fn unpublish(&self, volume: &Volume, target: &Path) -> Result<(), FlameError>;
}

/// Persist each newly created directory entry, including a configured root
/// whose parent directories did not exist before this process started.
pub fn durable_directory(path: &Path) -> Result<(), FlameError> {
    let mut missing = Vec::new();
    let mut ancestor = path;
    while !ancestor
        .try_exists()
        .map_err(|error| FlameError::Storage(error.to_string()))?
    {
        missing.push(ancestor.to_path_buf());
        ancestor = ancestor
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
    }
    fs::create_dir_all(path).map_err(|error| FlameError::Storage(error.to_string()))?;
    for directory in missing.into_iter().rev() {
        let parent = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|error| FlameError::Storage(error.to_string()))?;
    }
    Ok(())
}
