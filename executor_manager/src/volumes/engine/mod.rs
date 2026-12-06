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

//! CSI Node clients for runtime publication. Publication ownership and
//! filesystem recovery belong to the caller.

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
    async fn publish(
        &self,
        volume: &Volume,
        target: &Path,
        read_only: bool,
    ) -> Result<(), FlameError>;
    async fn unpublish(&self, volume: &Volume, target: &Path) -> Result<(), FlameError>;
}
