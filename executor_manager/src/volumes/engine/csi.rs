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

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use common::apis::Volume;
use common::FlameError;
use rpc::csi::v1 as csi;
use tonic::transport::{Channel, Endpoint};

use super::Node;

const TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct CsiNode {
    endpoint: url::Url,
    channel: tokio::sync::OnceCell<Channel>,
}

fn network(error: impl std::fmt::Display) -> FlameError {
    FlameError::Network(format!("CSI Node: {error}"))
}

fn status(error: tonic::Status) -> FlameError {
    // Driver diagnostics may contain backend paths or credentials.
    FlameError::Network(format!("CSI Node returned {}", error.code()))
}

impl CsiNode {
    pub(super) fn new(endpoint: &str) -> Result<Self, FlameError> {
        let endpoint = url::Url::parse(endpoint).map_err(network)?;
        let valid = endpoint.username().is_empty()
            && endpoint.password().is_none()
            && endpoint.query().is_none()
            && endpoint.fragment().is_none()
            && match endpoint.scheme() {
                "unix" => {
                    endpoint.host_str().is_none()
                        && endpoint.path().starts_with('/')
                        && endpoint.path().len() > 1
                        && !endpoint.path().contains('%')
                }
                "tcp" => {
                    endpoint.host_str().is_some()
                        && endpoint.port().is_some_and(|port| port != 0)
                        && matches!(endpoint.path(), "" | "/")
                }
                _ => false,
            };
        if !valid {
            return Err(FlameError::InvalidConfig(
                "CSI Node endpoint must be unix:///absolute/socket or tcp://host:port".into(),
            ));
        }
        Ok(Self {
            endpoint,
            channel: tokio::sync::OnceCell::new(),
        })
    }

    async fn connect(&self) -> Result<Channel, FlameError> {
        // Bound this caller's wait for shared channel initialization. The
        // transport separately bounds individual connection/reconnection attempts.
        tokio::time::timeout(
            TIMEOUT,
            self.channel.get_or_try_init(|| self.open_channel()),
        )
        .await
        .map_err(network)?
        .cloned()
    }

    async fn open_channel(&self) -> Result<Channel, FlameError> {
        if self.endpoint.scheme() == "unix" {
            #[cfg(unix)]
            {
                use hyper_util::rt::TokioIo;
                use tokio::net::UnixStream;
                use tower::service_fn;
                let path = self.endpoint.path().to_string();
                return Endpoint::from_static("http://[::]:50051")
                    .connect_timeout(TIMEOUT)
                    .connect_with_connector(service_fn(move |_| {
                        let path = path.clone();
                        async move { UnixStream::connect(path).await.map(TokioIo::new) }
                    }))
                    .await
                    .map_err(network);
            }
            #[cfg(not(unix))]
            return Err(FlameError::InvalidConfig(
                "CSI Unix sockets require Unix".into(),
            ));
        }
        Endpoint::from_shared(self.endpoint.as_str().replacen("tcp://", "http://", 1))
            .map_err(network)?
            .connect_timeout(TIMEOUT)
            .connect()
            .await
            .map_err(network)
    }

    async fn negotiate(&self, publish: bool) -> Result<String, FlameError> {
        let channel = self.connect().await?;
        let mut identity = csi::identity_client::IdentityClient::new(channel.clone());
        let info = identity
            .get_plugin_info(csi::GetPluginInfoRequest {})
            .await
            .map_err(status)?
            .into_inner();
        if info.name.is_empty()
            || info.name.len() > 63
            || !info.name.as_bytes()[0].is_ascii_alphanumeric()
            || !info.name.as_bytes()[info.name.len() - 1].is_ascii_alphanumeric()
            || !info
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
            || info.vendor_version.is_empty()
        {
            return Err(FlameError::InvalidState(
                "CSI Node plugin returned invalid identity".into(),
            ));
        }
        let mut node = csi::node_client::NodeClient::new(channel);
        if publish {
            let probe = identity
                .probe(csi::ProbeRequest {})
                .await
                .map_err(status)?
                .into_inner();
            if probe.ready == Some(false) {
                return Err(FlameError::Network("CSI Node plugin is not ready".into()));
            }
            let capabilities = identity
                .get_plugin_capabilities(csi::GetPluginCapabilitiesRequest {})
                .await
                .map_err(status)?
                .into_inner();
            for capability in capabilities.capabilities {
                if let Some(csi::plugin_capability::Type::Service(service)) = capability.r#type {
                    if service.r#type
                        == csi::plugin_capability::service::Type::VolumeAccessibilityConstraints
                            as i32
                    {
                        return Err(FlameError::InvalidConfig(
                            "CSI topology constraints are not supported".into(),
                        ));
                    }
                }
            }
            let capabilities = node
                .node_get_capabilities(csi::NodeGetCapabilitiesRequest {})
                .await
                .map_err(status)?
                .into_inner();
            for capability in capabilities.capabilities {
                if let Some(csi::node_service_capability::Type::Rpc(rpc)) = capability.r#type {
                    if rpc.r#type
                        == csi::node_service_capability::rpc::Type::StageUnstageVolume as i32
                    {
                        return Err(FlameError::InvalidConfig(
                            "CSI staging is not supported for shared filesystem publications"
                                .into(),
                        ));
                    }
                }
            }
            let info = node
                .node_get_info(csi::NodeGetInfoRequest {})
                .await
                .map_err(status)?
                .into_inner();
            if info.node_id.is_empty()
                || info.max_volumes_per_node < 0
                || info
                    .accessible_topology
                    .is_some_and(|topology| !topology.segments.is_empty())
            {
                return Err(FlameError::InvalidConfig(
                    "CSI Node reports invalid identity or unsupported topology".into(),
                ));
            }
        }
        Ok(info.name)
    }

    async fn checked_node(
        &self,
        volume: &Volume,
        publish: bool,
    ) -> Result<csi::node_client::NodeClient<Channel>, FlameError> {
        let driver_name = self.negotiate(publish).await?;
        if volume
            .driver_name
            .as_deref()
            .is_some_and(|expected| expected != driver_name)
        {
            return Err(FlameError::InvalidState(
                "CSI Node identity differs from provisioned volume".into(),
            ));
        }
        Ok(csi::node_client::NodeClient::new(self.connect().await?))
    }
}

#[async_trait]
impl Node for CsiNode {
    async fn identity(&self) -> Result<String, FlameError> {
        tokio::time::timeout(TIMEOUT, self.negotiate(true))
            .await
            .map_err(network)?
    }

    async fn publish(
        &self,
        volume: &Volume,
        target: &Path,
        read_only: bool,
    ) -> Result<(), FlameError> {
        let operation = async {
            let mut node = self.checked_node(volume, true).await?;
            let capability = csi::VolumeCapability {
                access_type: Some(csi::volume_capability::AccessType::Mount(Default::default())),
                access_mode: Some(csi::volume_capability::AccessMode {
                    mode: if volume.attributes.read_only {
                        csi::volume_capability::access_mode::Mode::MultiNodeReaderOnly as i32
                    } else {
                        csi::volume_capability::access_mode::Mode::MultiNodeMultiWriter as i32
                    },
                }),
            };
            node.node_publish_volume(csi::NodePublishVolumeRequest {
                volume_id: volume
                    .volume_handle
                    .clone()
                    .filter(|handle| !handle.is_empty())
                    .ok_or_else(|| {
                        FlameError::InvalidState(
                            "CSI Node publish requires a backend handle".into(),
                        )
                    })?,
                target_path: target
                    .to_str()
                    .ok_or_else(|| FlameError::InvalidConfig("CSI target must be UTF-8".into()))?
                    .into(),
                volume_capability: Some(capability),
                readonly: read_only,
                volume_context: volume.volume_context.clone(),
                ..Default::default()
            })
            .await
            .map_err(status)?;
            Ok(())
        };
        tokio::time::timeout(TIMEOUT, operation)
            .await
            .map_err(network)?
    }

    async fn unpublish(&self, volume: &Volume, target: &Path) -> Result<(), FlameError> {
        let operation = async {
            let mut node = self.checked_node(volume, false).await?;
            let request = csi::NodeUnpublishVolumeRequest {
                volume_id: volume
                    .volume_handle
                    .clone()
                    .filter(|handle| !handle.is_empty())
                    .ok_or_else(|| {
                        FlameError::InvalidState("CSI cleanup requires a backend handle".into())
                    })?,
                target_path: target
                    .to_str()
                    .ok_or_else(|| FlameError::InvalidConfig("CSI target must be UTF-8".into()))?
                    .into(),
            };
            match node.node_unpublish_volume(request).await {
                Ok(_) => Ok(()),
                Err(error) if error.code() == tonic::Code::NotFound => Ok(()),
                Err(error) => Err(status(error)),
            }
        };
        tokio::time::timeout(TIMEOUT, operation)
            .await
            .map_err(network)?
    }
}

#[cfg(test)]
mod tests;
