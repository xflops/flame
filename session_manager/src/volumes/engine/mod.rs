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

use std::sync::Arc;

use async_trait::async_trait;
use common::apis::Volume;
use common::FlameError;

pub mod csi;

/// Construct the configured volume backend behind the engine interface.
/// Transport connections remain lazy until a lifecycle operation executes.
pub fn connect(endpoint: &str) -> Result<Arc<dyn Controller>, FlameError> {
    Ok(Arc::new(csi::CsiController::new(endpoint)?))
}

/// Volume Controller engine. Identity is persisted before any provisioning side effect.
#[async_trait]
pub trait Controller: Send + Sync {
    async fn identity(&self) -> Result<String, FlameError>;
    /// Return a snapshot with backend properties populated. Lifecycle state,
    /// UUID, attributes and events remain owned by state/storage.
    /// Callers merge only backend properties into freshly loaded metadata.
    async fn provision(&self, volume: &Volume) -> Result<Volume, FlameError>;
    /// Recover backend identity for deletion without requiring workload readiness.
    /// The returned snapshot has the same metadata ownership contract as provision.
    async fn recover(&self, volume: &Volume) -> Result<Volume, FlameError> {
        self.provision(volume).await
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_validates_configuration_without_contacting_backend() {
        let _: Arc<dyn Controller> = connect("unix:///unused/controller.sock").unwrap();
        let _: Arc<dyn Controller> = connect("tcp://127.0.0.1:1").unwrap();
        assert!(matches!(
            connect("http://127.0.0.1:1"),
            Err(FlameError::InvalidConfig(_))
        ));
    }
}
