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
use std::time::Duration;

use async_trait::async_trait;
use common::apis::Volume;
use common::FlameError;
use rpc::csi::v1 as csi;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Response, Status};

use super::Controller;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct CsiController {
    endpoint: url::Url,
    timeout: Duration,
    channel: Arc<tokio::sync::OnceCell<Channel>>,
    driver_name: Arc<tokio::sync::RwLock<Option<String>>>,
}

impl CsiController {
    pub fn new(endpoint: &str) -> Result<Self, FlameError> {
        let endpoint = url::Url::parse(endpoint)
            .map_err(|error| FlameError::InvalidConfig(format!("invalid CSI endpoint: {error}")))?;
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
                "CSI endpoint must be unix:///absolute/socket or tcp://host:port without credentials/query".into(),
            ));
        }
        Ok(Self {
            endpoint,
            timeout: DEFAULT_TIMEOUT,
            channel: Arc::new(tokio::sync::OnceCell::new()),
            driver_name: Arc::new(tokio::sync::RwLock::new(None)),
        })
    }

    async fn connect(&self) -> Result<Channel, FlameError> {
        // Failed or cancelled initialization leaves the cell retryable. Channel
        // clones share the transport, which reconnects after connection loss.
        tokio::time::timeout(
            self.timeout,
            self.channel.get_or_try_init(|| self.open_channel()),
        )
        .await
        .map_err(|_| FlameError::Network("CSI connection deadline exceeded".into()))?
        .cloned()
    }

    async fn open_channel(&self) -> Result<Channel, FlameError> {
        let connect = async {
            if self.endpoint.scheme() == "unix" {
                #[cfg(unix)]
                {
                    use hyper_util::rt::TokioIo;
                    use tokio::net::UnixStream;
                    use tower::service_fn;
                    let path = self.endpoint.path().to_string();
                    return Endpoint::from_static("http://[::]:50051")
                        .connect_timeout(self.timeout)
                        .timeout(self.timeout)
                        .connect_with_connector(service_fn(move |_| {
                            let path = path.clone();
                            async move { UnixStream::connect(path).await.map(TokioIo::new) }
                        }))
                        .await
                        .map_err(network_error);
                }
                #[cfg(not(unix))]
                return Err(FlameError::InvalidConfig(
                    "CSI Unix sockets require Unix".into(),
                ));
            }
            let uri = self.endpoint.as_str().replacen("tcp://", "http://", 1);
            Endpoint::from_shared(uri)
                .map_err(network_error)?
                .connect_timeout(self.timeout)
                .timeout(self.timeout)
                .connect()
                .await
                .map_err(network_error)
        };
        tokio::time::timeout(self.timeout, connect)
            .await
            .map_err(|_| FlameError::Network("CSI connection deadline exceeded".into()))?
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.set_timeout(self.timeout);
        request
    }

    async fn deadline<T>(
        &self,
        rpc: impl std::future::Future<Output = Result<Response<T>, Status>>,
    ) -> Result<Response<T>, FlameError> {
        // Tonic's request timeout starts after readiness. Bound the complete
        // RPC future so cached-channel queues and reconnects cannot wait forever.
        tokio::time::timeout(self.timeout, rpc)
            .await
            .map_err(|_| FlameError::Network("CSI RPC deadline exceeded".into()))?
            .map_err(csi_error)
    }

    async fn negotiate(&self) -> Result<String, FlameError> {
        let channel = self.connect().await?;
        let mut identity = csi::identity_client::IdentityClient::new(channel.clone());
        let info = self
            .deadline(identity.get_plugin_info(self.request(csi::GetPluginInfoRequest {})))
            .await?
            .into_inner();
        let name = &info.name;
        if name.is_empty()
            || name.len() > 63
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name.as_bytes()[name.len() - 1].is_ascii_alphanumeric()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            || info.vendor_version.is_empty()
        {
            return Err(FlameError::InvalidState(
                "CSI plugin returned invalid identity".into(),
            ));
        }
        let caps = self
            .deadline(
                identity
                    .get_plugin_capabilities(self.request(csi::GetPluginCapabilitiesRequest {})),
            )
            .await?
            .into_inner();
        let mut controller_service = false;
        for cap in caps.capabilities {
            if let Some(csi::plugin_capability::Type::Service(service)) = cap.r#type {
                use csi::plugin_capability::service::Type;
                if service.r#type == Type::VolumeAccessibilityConstraints as i32 {
                    return Err(FlameError::InvalidConfig(
                        "CSI topology constraints are not supported".into(),
                    ));
                }
                controller_service |= service.r#type == Type::ControllerService as i32;
            }
        }
        if !controller_service {
            return Err(FlameError::InvalidConfig(
                "CSI plugin does not advertise a Controller service".into(),
            ));
        }
        let probe = self
            .deadline(identity.probe(self.request(csi::ProbeRequest {})))
            .await?
            .into_inner();
        if probe.ready == Some(false) {
            return Err(FlameError::Network("CSI plugin is not ready".into()));
        }
        let mut controller = csi::controller_client::ControllerClient::new(channel.clone());
        let caps = self
            .deadline(controller.controller_get_capabilities(
                self.request(csi::ControllerGetCapabilitiesRequest {}),
            ))
            .await?
            .into_inner();
        let mut create_delete = false;
        for cap in caps.capabilities {
            if let Some(csi::controller_service_capability::Type::Rpc(rpc)) = cap.r#type {
                use csi::controller_service_capability::rpc::Type;
                if rpc.r#type == Type::PublishUnpublishVolume as i32 {
                    return Err(FlameError::InvalidConfig(
                        "CSI Controller attachment is not supported".into(),
                    ));
                }
                create_delete |= rpc.r#type == Type::CreateDeleteVolume as i32;
            }
        }
        if !create_delete {
            return Err(FlameError::InvalidConfig(
                "CSI Controller must support CreateVolume/DeleteVolume".into(),
            ));
        }
        {
            let mut current = self.driver_name.write().await;
            *current = Some(info.name.clone());
        }
        // Use this call's verified identity, not a concurrent negotiation's.
        Ok(info.name)
    }

    async fn checked_controller(
        &self,
        volume: &Volume,
    ) -> Result<csi::controller_client::ControllerClient<Channel>, FlameError> {
        let driver_name = self.negotiate().await?;
        if volume.driver_name.as_deref() != Some(driver_name.as_str()) {
            return Err(FlameError::InvalidState(
                "CSI driver identity differs from persisted volume identity".into(),
            ));
        }
        Ok(csi::controller_client::ControllerClient::new(
            self.connect().await?,
        ))
    }
    fn create_request(volume: &Volume) -> Result<csi::CreateVolumeRequest, FlameError> {
        volume.validate()?;
        let capacity_range = volume
            .attributes
            .capacity_bytes
            .map(|capacity| {
                i64::try_from(capacity)
                    .map(|required_bytes| csi::CapacityRange {
                        required_bytes,
                        limit_bytes: 0,
                    })
                    .map_err(|_| {
                        FlameError::InvalidConfig("CSI capacity exceeds signed 64-bit range".into())
                    })
            })
            .transpose()?;
        Ok(csi::CreateVolumeRequest {
            name: volume.id().to_string(),
            capacity_range,
            volume_capabilities: vec![volume_capability(volume)],
            parameters: volume.attributes.parameters.clone(),
            ..Default::default()
        })
    }

    /// Replay the validated Create request. The returned handle remains usable
    /// for cleanup even when subsequent readiness validation fails.
    async fn create_volume(
        &self,
        client: &mut csi::controller_client::ControllerClient<Channel>,
        request: csi::CreateVolumeRequest,
    ) -> Result<csi::Volume, FlameError> {
        let response = self
            .deadline(client.create_volume(self.request(request)))
            .await?
            .into_inner();
        let created = response.volume.ok_or_else(|| {
            FlameError::InvalidState("CSI CreateVolume returned no volume".into())
        })?;
        if created.volume_id.is_empty() {
            return Err(FlameError::InvalidState(
                "CSI CreateVolume returned an empty handle".into(),
            ));
        }
        Ok(created)
    }
}

fn volume_capability(volume: &Volume) -> csi::VolumeCapability {
    csi::VolumeCapability {
        access_type: Some(csi::volume_capability::AccessType::Mount(
            csi::volume_capability::MountVolume::default(),
        )),
        access_mode: Some(csi::volume_capability::AccessMode {
            mode: if volume.attributes.read_only {
                csi::volume_capability::access_mode::Mode::MultiNodeReaderOnly as i32
            } else {
                csi::volume_capability::access_mode::Mode::MultiNodeMultiWriter as i32
            },
        }),
    }
}

#[async_trait]
impl Controller for CsiController {
    async fn identity(&self) -> Result<String, FlameError> {
        self.negotiate().await
    }

    async fn provision(&self, volume: &Volume) -> Result<Volume, FlameError> {
        let request = Self::create_request(volume)?;
        let mut client = self.checked_controller(volume).await?;
        let created = self.create_volume(&mut client, request).await?;
        if created.capacity_bytes < 0
            || (created.capacity_bytes > 0
                && volume
                    .attributes
                    .capacity_bytes
                    .is_some_and(|capacity| (created.capacity_bytes as u64) < capacity))
            || !created.accessible_topology.is_empty()
            || created.content_source.is_some()
        {
            return Err(FlameError::InvalidState("CSI CreateVolume returned invalid handle, capacity or unsupported topology/content source".into()));
        }
        let validated = self
            .deadline(client.validate_volume_capabilities(self.request(
                csi::ValidateVolumeCapabilitiesRequest {
                    volume_id: created.volume_id.clone(),
                    volume_context: created.volume_context.clone(),
                    volume_capabilities: vec![volume_capability(volume)],
                    parameters: volume.attributes.parameters.clone(),
                    ..Default::default()
                },
            )))
            .await?
            .into_inner();
        let confirmed = validated.confirmed.ok_or_else(|| {
            FlameError::InvalidState("CSI Controller rejected requested volume capabilities".into())
        })?;
        if !confirmed
            .volume_capabilities
            .contains(&volume_capability(volume))
        {
            return Err(FlameError::InvalidState(
                "CSI Controller did not confirm requested filesystem access mode".into(),
            ));
        }
        let mut provisioned = volume.clone();
        provisioned.volume_handle = Some(created.volume_id);
        provisioned.volume_context = created.volume_context;
        provisioned.capacity_bytes =
            (created.capacity_bytes > 0).then_some(created.capacity_bytes as u64);
        Ok(provisioned)
    }

    async fn recover(&self, volume: &Volume) -> Result<Volume, FlameError> {
        let request = Self::create_request(volume)?;
        let mut client = self.checked_controller(volume).await?;
        let created = self.create_volume(&mut client, request).await?;
        // These backend properties are retained only in DELETING state. A backend handle
        // must remain deletable even when capacity/topology/capabilities are not
        // acceptable for workload use. Negative/unknown capacity is not stored.
        let mut recovered = volume.clone();
        recovered.volume_handle = Some(created.volume_id);
        recovered.volume_context = created.volume_context;
        recovered.capacity_bytes =
            (created.capacity_bytes > 0).then_some(created.capacity_bytes as u64);
        Ok(recovered)
    }

    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        let handle = volume
            .volume_handle
            .as_deref()
            .filter(|handle| !handle.is_empty())
            .ok_or_else(|| {
                FlameError::InvalidState(
                    "CSI DeleteVolume requires a recovered volume handle".into(),
                )
            })?;
        let mut client = self.checked_controller(volume).await?;
        self.deadline(client.delete_volume(self.request(csi::DeleteVolumeRequest {
            volume_id: handle.to_string(),
            ..Default::default()
        })))
        .await?;
        Ok(())
    }
}

fn network_error(error: impl std::fmt::Display) -> FlameError {
    FlameError::Network(format!("CSI transport: {error}"))
}

fn csi_error(error: Status) -> FlameError {
    // CSI diagnostics may contain backend credentials/paths; preserve the code,
    // while the lifecycle manager records a safe event for the resource.
    let message = format!("CSI Controller returned {}", error.code());
    match error.code() {
        Code::InvalidArgument | Code::OutOfRange | Code::Unimplemented => {
            FlameError::InvalidConfig(message)
        }
        Code::AlreadyExists => FlameError::AlreadyExist(message),
        Code::FailedPrecondition => FlameError::InvalidState(message),
        _ => FlameError::Network(message),
    }
}

#[cfg(test)]
mod tests;
