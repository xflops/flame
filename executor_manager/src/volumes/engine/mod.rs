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

//! CSI Node clients and capability discovery. Publication ownership and
//! filesystem recovery belong to the caller.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use common::apis::Volume;
use common::FlameError;

mod csi;

pub fn connect(endpoint: &str) -> Result<Arc<dyn Node>, FlameError> {
    Ok(Arc::new(csi::CsiNode::new(endpoint)?))
}

#[async_trait]
pub trait Node: Send + Sync {
    async fn identity(&self) -> Result<String, FlameError>;
    async fn publish(
        &self,
        volume: &Volume,
        target: &Path,
        read_only: bool,
    ) -> Result<(), FlameError>;
    async fn unpublish(&self, volume: &Volume, target: &Path) -> Result<(), FlameError>;
}

/// Discover only drivers whose Node identity and shared-filesystem capabilities
/// are usable by this Linux worker. One unavailable plugin must not prevent
/// volume-free workloads or other aliases from registering. Failed aliases are
/// omitted and can be retried on a later node refresh.
pub async fn discover(endpoints: &HashMap<String, String>) -> HashMap<String, String> {
    if !cfg!(target_os = "linux") {
        return HashMap::new();
    }
    let discovered = futures_util::future::join_all(endpoints.iter().map(|(alias, endpoint)| async move {
        let result = match connect(endpoint) {
            Ok(node) => node.identity().await,
            Err(error) => Err(error),
        };
        match result {
            Ok(identity) => Some((alias.clone(), identity)),
            Err(error) => {
                tracing::warn!(driver = %alias, %error, "CSI Node unavailable for volume placement");
                None
            }
        }
    })).await;
    discovered.into_iter().flatten().collect()
}
