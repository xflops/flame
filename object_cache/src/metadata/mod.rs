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

//! Shared frontend metadata queries for the controller and volume manager.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::apis::{normalize_volume_name, Volume};
use common::ctx::FlameCluster;
use common::FlameError;
use rpc::flame::v1::frontend_client::FrontendClient;
use rpc::flame::v1::{
    ApplicationList, GetVolumeRequest, ListApplicationsRequest, ListSessionsRequest,
    ListVolumesRequest, SessionList, VolumeList,
};
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::Status;

const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

#[async_trait]
pub(crate) trait Metadata: Send + Sync {
    async fn get_volume(&self, name: &str) -> Result<Volume, Status>;
    async fn list_volumes(&self, request: ListVolumesRequest) -> Result<VolumeList, Status>;
    async fn list_applications(
        &self,
        request: ListApplicationsRequest,
    ) -> Result<ApplicationList, Status>;
    async fn list_sessions(&self, request: ListSessionsRequest) -> Result<SessionList, Status>;
}

struct MetadataClient {
    frontend: FrontendClient<Channel>,
}

/// Build one lazy connection; sharing the client preserves the selected cluster/TLS settings.
pub(crate) fn connect(cluster: &FlameCluster) -> Result<Arc<dyn Metadata>, FlameError> {
    let mut endpoint = Endpoint::from_shared(cluster.endpoint.clone()).map_err(|error| {
        FlameError::InvalidConfig(format!(
            "invalid FSM frontend endpoint <{}>: {}",
            cluster.endpoint, error
        ))
    })?;
    if cluster.requires_tls() {
        let tls = match cluster.tls.as_ref() {
            Some(tls) => tls.client_tls_config()?,
            None => ClientTlsConfig::new().with_native_roots(),
        };
        endpoint = endpoint.tls_config(tls).map_err(|error| {
            FlameError::InvalidConfig(format!(
                "invalid TLS configuration for FSM frontend <{}>: {}",
                cluster.endpoint, error
            ))
        })?;
    }
    Ok(Arc::new(MetadataClient {
        frontend: FrontendClient::new(endpoint.connect_lazy()),
    }))
}

#[async_trait]
impl Metadata for MetadataClient {
    async fn list_volumes(&self, request: ListVolumesRequest) -> Result<VolumeList, Status> {
        tokio::time::timeout(QUERY_TIMEOUT, self.frontend.clone().list_volumes(request))
            .await
            .map_err(|_| Status::deadline_exceeded("volume listing timed out"))?
            .map(tonic::Response::into_inner)
    }

    async fn get_volume(&self, name: &str) -> Result<Volume, Status> {
        let name = normalize_volume_name(name).map_err(Status::from)?;
        let response = tokio::time::timeout(
            QUERY_TIMEOUT,
            self.frontend
                .clone()
                .get_volume(GetVolumeRequest { name: name.clone() }),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("volume lookup timed out"))??
        .into_inner();
        let volume = Volume::try_from(response).map_err(Status::from)?;
        if volume.name() != name {
            return Err(Status::data_loss("volume lookup returned a different name"));
        }
        Ok(volume)
    }

    async fn list_applications(
        &self,
        request: ListApplicationsRequest,
    ) -> Result<ApplicationList, Status> {
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.frontend.clone().list_applications(request),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("application lookup timed out"))?
        .map(tonic::Response::into_inner)
    }

    async fn list_sessions(&self, request: ListSessionsRequest) -> Result<SessionList, Status> {
        tokio::time::timeout(QUERY_TIMEOUT, self.frontend.clone().list_sessions(request))
            .await
            .map_err(|_| Status::deadline_exceeded("session lookup timed out"))?
            .map(tonic::Response::into_inner)
    }
}
