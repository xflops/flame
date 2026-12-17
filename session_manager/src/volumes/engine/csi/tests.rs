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

use super::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tonic::Response;

#[derive(Clone)]
struct Plugin(Arc<Mutex<PluginState>>);

struct PluginState {
    name: String,
    version: String,
    ready: Option<bool>,
    controller: bool,
    topology: bool,
    attachment: bool,
    create_delete: bool,
    confirm: bool,
    handle: String,
    capacity: i64,
    returned_topology: bool,
    validations: usize,
    create_error: Option<Code>,
    delete_error: Option<Code>,
    delay: Duration,
    creates: Vec<csi::CreateVolumeRequest>,
    deletes: Vec<csi::DeleteVolumeRequest>,
}

impl Default for Plugin {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(PluginState {
            name: "nfs.csi.k8s.io".into(),
            version: "test".into(),
            ready: None,
            controller: true,
            topology: false,
            attachment: false,
            create_delete: true,
            confirm: true,
            handle: "opaque#Handle".into(),
            capacity: 1024,
            returned_topology: false,
            validations: 0,
            create_error: None,
            delete_error: None,
            delay: Duration::ZERO,
            creates: Vec::new(),
            deletes: Vec::new(),
        })))
    }
}

#[tonic::async_trait]
impl csi::identity_server::Identity for Plugin {
    async fn get_plugin_info(
        &self,
        _: Request<csi::GetPluginInfoRequest>,
    ) -> Result<Response<csi::GetPluginInfoResponse>, Status> {
        let (name, vendor_version, delay) = {
            let state = self.0.lock().unwrap();
            (state.name.clone(), state.version.clone(), state.delay)
        };
        tokio::time::sleep(delay).await;
        Ok(Response::new(csi::GetPluginInfoResponse {
            name,
            vendor_version,
            ..Default::default()
        }))
    }

    async fn get_plugin_capabilities(
        &self,
        _: Request<csi::GetPluginCapabilitiesRequest>,
    ) -> Result<Response<csi::GetPluginCapabilitiesResponse>, Status> {
        let state = self.0.lock().unwrap();
        let capabilities = [
            (
                state.controller,
                csi::plugin_capability::service::Type::ControllerService,
            ),
            (
                state.topology,
                csi::plugin_capability::service::Type::VolumeAccessibilityConstraints,
            ),
        ]
        .into_iter()
        .filter(|(enabled, _)| *enabled)
        .map(|(_, kind)| csi::PluginCapability {
            r#type: Some(csi::plugin_capability::Type::Service(
                csi::plugin_capability::Service {
                    r#type: kind as i32,
                },
            )),
        })
        .collect();
        Ok(Response::new(csi::GetPluginCapabilitiesResponse {
            capabilities,
        }))
    }

    async fn probe(
        &self,
        _: Request<csi::ProbeRequest>,
    ) -> Result<Response<csi::ProbeResponse>, Status> {
        Ok(Response::new(csi::ProbeResponse {
            ready: self.0.lock().unwrap().ready,
        }))
    }
}

#[tonic::async_trait]
impl csi::controller_server::Controller for Plugin {
    async fn create_volume(
        &self,
        request: Request<csi::CreateVolumeRequest>,
    ) -> Result<Response<csi::CreateVolumeResponse>, Status> {
        let mut state = self.0.lock().unwrap();
        state.creates.push(request.into_inner());
        if let Some(code) = state.create_error.take() {
            return Err(Status::new(code, "private server credentials"));
        }
        Ok(Response::new(csi::CreateVolumeResponse {
            volume: Some(csi::Volume {
                volume_id: state.handle.clone(),
                capacity_bytes: state.capacity,
                accessible_topology: if state.returned_topology {
                    vec![csi::Topology {
                        segments: HashMap::from([("zone".into(), "restricted".into())]),
                    }]
                } else {
                    Vec::new()
                },
                volume_context: HashMap::from([("server".into(), "NfsServer".into())]),
                ..Default::default()
            }),
        }))
    }

    async fn delete_volume(
        &self,
        request: Request<csi::DeleteVolumeRequest>,
    ) -> Result<Response<csi::DeleteVolumeResponse>, Status> {
        let mut state = self.0.lock().unwrap();
        state.deletes.push(request.into_inner());
        if let Some(code) = state.delete_error.take() {
            return Err(Status::new(code, "private backend path"));
        }
        Ok(Response::new(csi::DeleteVolumeResponse {}))
    }

    async fn validate_volume_capabilities(
        &self,
        request: Request<csi::ValidateVolumeCapabilitiesRequest>,
    ) -> Result<Response<csi::ValidateVolumeCapabilitiesResponse>, Status> {
        let request = request.into_inner();
        let confirm = {
            let mut state = self.0.lock().unwrap();
            state.validations += 1;
            state.confirm
        };
        Ok(Response::new(csi::ValidateVolumeCapabilitiesResponse {
            confirmed: confirm.then_some(csi::validate_volume_capabilities_response::Confirmed {
                volume_capabilities: request.volume_capabilities,
                volume_context: request.volume_context,
                parameters: request.parameters,
                ..Default::default()
            }),
            message: String::new(),
        }))
    }

    async fn controller_get_capabilities(
        &self,
        _: Request<csi::ControllerGetCapabilitiesRequest>,
    ) -> Result<Response<csi::ControllerGetCapabilitiesResponse>, Status> {
        let state = self.0.lock().unwrap();
        let capabilities = [
            (
                state.create_delete,
                csi::controller_service_capability::rpc::Type::CreateDeleteVolume,
            ),
            (
                state.attachment,
                csi::controller_service_capability::rpc::Type::PublishUnpublishVolume,
            ),
        ]
        .into_iter()
        .filter(|(enabled, _)| *enabled)
        .map(|(_, kind)| csi::ControllerServiceCapability {
            r#type: Some(csi::controller_service_capability::Type::Rpc(
                csi::controller_service_capability::Rpc {
                    r#type: kind as i32,
                },
            )),
        })
        .collect();
        Ok(Response::new(csi::ControllerGetCapabilitiesResponse {
            capabilities,
        }))
    }
    async fn controller_publish_volume(
        &self,
        _: Request<csi::ControllerPublishVolumeRequest>,
    ) -> Result<Response<csi::ControllerPublishVolumeResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn controller_unpublish_volume(
        &self,
        _: Request<csi::ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<csi::ControllerUnpublishVolumeResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn list_volumes(
        &self,
        _: Request<csi::ListVolumesRequest>,
    ) -> Result<Response<csi::ListVolumesResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn get_capacity(
        &self,
        _: Request<csi::GetCapacityRequest>,
    ) -> Result<Response<csi::GetCapacityResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn create_snapshot(
        &self,
        _: Request<csi::CreateSnapshotRequest>,
    ) -> Result<Response<csi::CreateSnapshotResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn delete_snapshot(
        &self,
        _: Request<csi::DeleteSnapshotRequest>,
    ) -> Result<Response<csi::DeleteSnapshotResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn list_snapshots(
        &self,
        _: Request<csi::ListSnapshotsRequest>,
    ) -> Result<Response<csi::ListSnapshotsResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn controller_expand_volume(
        &self,
        _: Request<csi::ControllerExpandVolumeRequest>,
    ) -> Result<Response<csi::ControllerExpandVolumeResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn controller_get_volume(
        &self,
        _: Request<csi::ControllerGetVolumeRequest>,
    ) -> Result<Response<csi::ControllerGetVolumeResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
    async fn controller_modify_volume(
        &self,
        _: Request<csi::ControllerModifyVolumeRequest>,
    ) -> Result<Response<csi::ControllerModifyVolumeResponse>, Status> {
        Err(Status::unimplemented("outside shared filesystem profile"))
    }
}

struct Fixture {
    plugin: Plugin,
    client: CsiController,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    connections: Arc<std::sync::atomic::AtomicUsize>,
    sockets: Arc<Mutex<Vec<std::net::TcpStream>>>,
}

impl Fixture {
    async fn tcp() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::with_listener(listener, None).await
    }

    async fn with_listener(
        listener: tokio::net::TcpListener,
        client: Option<CsiController>,
    ) -> Self {
        let address = listener.local_addr().unwrap();
        let plugin = Plugin::default();
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sockets = Arc::new(Mutex::new(Vec::new()));
        let incoming = futures::stream::unfold(
            (listener, connections.clone(), sockets.clone()),
            |(listener, connections, sockets)| async move {
                let (socket, _) = listener.accept().await.ok()?;
                let socket = socket.into_std().ok()?;
                sockets.lock().unwrap().push(socket.try_clone().ok()?);
                let socket = tokio::net::TcpStream::from_std(socket).ok()?;
                connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some((
                    Ok::<_, std::io::Error>(socket),
                    (listener, connections, sockets),
                ))
            },
        );
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(csi::identity_server::IdentityServer::new(plugin.clone()))
                .add_service(csi::controller_server::ControllerServer::new(
                    plugin.clone(),
                ))
                .serve_with_incoming(Box::pin(incoming)),
        );
        Self {
            plugin,
            client: client
                .unwrap_or_else(|| CsiController::new(&format!("tcp://{address}")).unwrap()),
            server,
            connections,
            sockets,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        for socket in self.sockets.lock().unwrap().iter() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn volume() -> Volume {
    let mut volume = Volume::new(common::apis::VolumeAttributes {
        name: "Workspace".into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: Some(512),
        read_only: false,
    });
    volume.parameters = HashMap::from([("server".into(), "NfsServer".into())]);
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume
}

#[test]
fn endpoints_require_explicit_valid_transport() {
    for value in [
        "unix:///run/flame/nfs.sock",
        "tcp://127.0.0.1:1234",
        "tcp://[::1]:1234",
    ] {
        CsiController::new(value).unwrap();
    }
    for value in [
        "/run/nfs.sock",
        "https://server:1234",
        "unix://server/run/nfs.sock",
        "unix:///",
        "unix:///run/a%20b",
        "tcp://server",
        "tcp://server:0",
        "tcp://user:pass@server:1234",
        "tcp://server:1234/path",
        "tcp://server:1234?token=secret",
    ] {
        assert!(CsiController::new(value).is_err(), "accepted {value}");
    }
}

#[tokio::test]
async fn cloned_controllers_share_one_connection_across_concurrent_operations() {
    let fixture = Fixture::tcp().await;
    assert!(fixture.client.channel.get().is_none());
    let clone = fixture.client.clone();
    let results = futures::future::join_all((0..16).map(|_| clone.identity())).await;
    assert!(results.into_iter().all(|result| result.is_ok()));
    let created = fixture.client.provision(&volume()).await.unwrap();
    clone.delete(&created).await.unwrap();
    assert!(Arc::ptr_eq(&fixture.client.channel, &clone.channel));
    assert_eq!(
        fixture
            .connections
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    fixture.plugin.0.lock().unwrap().name = "other.csi.example".into();
    assert!(matches!(
        clone.delete(&created).await,
        Err(FlameError::InvalidState(_))
    ));
}

#[tokio::test]
async fn failed_initial_connection_can_retry_when_backend_starts() {
    let address = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let mut client = CsiController::new(&format!("tcp://{address}")).unwrap();
    client.timeout = Duration::from_secs(1);
    assert!(client.identity().await.is_err());
    assert!(client.channel.get().is_none());
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    let fixture = Fixture::with_listener(listener, Some(client)).await;
    assert_eq!(fixture.client.identity().await.unwrap(), "nfs.csi.k8s.io");
    assert_eq!(
        fixture
            .connections
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn retained_channel_reconnects_after_backend_restart() {
    let mut fixture = Fixture::tcp().await;
    fixture.client.timeout = Duration::from_millis(250);
    fixture.client.identity().await.unwrap();
    let channel = fixture.client.channel.clone();
    let address = format!(
        "{}:{}",
        fixture.client.endpoint.host_str().unwrap(),
        fixture.client.endpoint.port().unwrap()
    );
    fixture.server.abort();
    let _ = (&mut fixture.server).await;
    {
        let sockets = fixture.sockets.lock().unwrap();
        for socket in sockets.iter() {
            socket.shutdown(std::net::Shutdown::Both).unwrap();
        }
    }
    let listener = tokio::net::TcpListener::bind(&address).await.unwrap();
    let replacement = Fixture::with_listener(listener, Some(fixture.client.clone())).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if replacement.client.identity().await.is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(Arc::ptr_eq(&replacement.client.channel, &channel));
    assert!(
        replacement
            .connections
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1
    );
}

#[tokio::test]
async fn cached_channel_concurrent_rpcs_bound_blackholed_reconnect_readiness() {
    let mut fixture = Fixture::tcp().await;
    let address = format!(
        "{}:{}",
        fixture.client.endpoint.host_str().unwrap(),
        fixture.client.endpoint.port().unwrap()
    );
    let connects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let connector_address = address.clone();
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .connect_timeout(DEFAULT_TIMEOUT)
        .timeout(DEFAULT_TIMEOUT)
        .connect_with_connector(tower::service_fn(move |_| {
            let address = connector_address.clone();
            let connects = connects.clone();
            async move {
                let socket = tokio::net::TcpStream::connect(address).await?;
                if connects.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0 {
                    // Hyper may mark its handshake ready before receiving server
                    // SETTINGS. Wait for the first server handshake byte in the
                    // reconnect connector to deterministically exercise queued
                    // Channel readiness rather than an already-ready request.
                    socket.peek(&mut [0; 1]).await?;
                }
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(socket))
            }
        }))
        .await
        .unwrap();
    fixture.client.channel.set(channel).unwrap();
    fixture.client.identity().await.unwrap();
    // A shorter RPC deadline must cover readiness independently of the timeout
    // configured on the already-retained transport.
    fixture.client.timeout = Duration::from_millis(100);
    let clone = fixture.client.clone();
    let channel = fixture.client.channel.clone();
    fixture.server.abort();
    let _ = (&mut fixture.server).await;
    {
        let sockets = fixture.sockets.lock().unwrap();
        for socket in sockets.iter() {
            socket.shutdown(std::net::Shutdown::Both).unwrap();
        }
    }
    let listener = tokio::net::TcpListener::bind(&address).await.unwrap();
    let (accepted_tx, mut accepted_rx) = tokio::sync::mpsc::unbounded_channel();
    let blackhole = tokio::spawn(async move {
        let mut sockets = Vec::new();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            // Keep TCP open but never send the HTTP/2 settings handshake.
            sockets.push(socket);
            accepted_tx.send(()).unwrap();
        }
    });
    // Drive reconnect separately so its backoff does not determine whether the
    // measured RPCs encounter the blackholed HTTP/2 handshake.
    let mut reconnect_client = fixture.client.clone();
    reconnect_client.timeout = Duration::from_secs(5);
    let reconnect = tokio::spawn(async move {
        loop {
            let _ = reconnect_client.identity().await;
            tokio::task::yield_now().await;
        }
    });
    let accepted = tokio::time::timeout(Duration::from_secs(5), accepted_rx.recv()).await;
    reconnect.abort();
    let _ = reconnect.await;
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        futures::future::join_all((0..16).map(|_| clone.identity())),
    )
    .await;
    blackhole.abort();
    let _ = blackhole.await;
    assert_eq!(
        accepted.unwrap(),
        Some(()),
        "the cached channel must reconnect"
    );
    let results = result.expect("cached RPCs exceeded their readiness deadline");
    assert!(Arc::ptr_eq(&clone.channel, &channel));
    for result in results {
        assert!(
            matches!(result, Err(FlameError::Network(ref message)) if message == "CSI RPC deadline exceeded"),
            "expected the complete RPC deadline, got {result:?}"
        );
    }
}

#[tokio::test]
async fn identity_requires_ready_controller_without_attachment_or_topology() {
    let fixture = Fixture::tcp().await;
    assert_eq!(fixture.client.identity().await.unwrap(), "nfs.csi.k8s.io");
    fixture.plugin.0.lock().unwrap().ready = Some(false);
    assert!(fixture.client.identity().await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.ready = Some(true);
        state.topology = true;
    }
    assert!(fixture.client.identity().await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.topology = false;
        state.attachment = true;
    }
    assert!(fixture.client.identity().await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.attachment = false;
        state.create_delete = false;
    }
    assert!(fixture.client.identity().await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.create_delete = true;
        state.controller = false;
    }
    assert!(fixture.client.identity().await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.controller = true;
        state.name = "invalid/name".into();
    }
    assert!(fixture.client.identity().await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.name = "nfs.csi.k8s.io".into();
        state.version.clear();
    }
    assert!(fixture.client.identity().await.is_err());
    assert!(fixture.plugin.0.lock().unwrap().creates.is_empty());
}

#[tokio::test]
async fn negotiated_state_is_shared_and_published_only_after_success() {
    let fixture = Fixture::tcp().await;
    let clone = fixture.client.clone();
    assert!(fixture.client.driver_name.read().await.is_none());
    assert!(Arc::ptr_eq(&fixture.client.driver_name, &clone.driver_name));
    let original = fixture.client.negotiate().await.unwrap();
    {
        let stored = clone.driver_name.read().await;
        assert_eq!(stored.as_ref(), Some(&original));
    }
    fixture.plugin.0.lock().unwrap().ready = Some(false);
    assert!(clone.negotiate().await.is_err());
    {
        let stored = fixture.client.driver_name.read().await;
        assert_eq!(stored.as_ref(), Some(&original));
    }
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.ready = Some(true);
        state.name = "other.csi.example".into();
    }
    assert!(matches!(
        clone.checked_controller(&volume()).await,
        Err(FlameError::InvalidState(_))
    ));
    {
        let stored = fixture.client.driver_name.read().await;
        assert_eq!(stored.as_deref(), Some("other.csi.example"));
    }
    assert_eq!(original, "nfs.csi.k8s.io");
    assert_eq!(
        fixture
            .connections
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn lost_create_response_retries_original_uuid_and_immutable_attributes() {
    let fixture = Fixture::tcp().await;
    fixture.plugin.0.lock().unwrap().create_error = Some(Code::Unavailable);
    let volume = volume();
    let error = fixture.client.provision(&volume).await.unwrap_err();
    assert!(!error.to_string().contains("credentials"));
    let provisioned = fixture.client.provision(&volume).await.unwrap();
    assert_eq!(provisioned.volume_handle.as_deref(), Some("opaque#Handle"));
    assert_eq!(provisioned.volume_context["server"], "NfsServer");
    assert_eq!(provisioned.capacity_bytes, Some(1024));
    assert_eq!(provisioned.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
    assert_eq!(provisioned.id, volume.id);
    assert_eq!(provisioned.attributes, volume.attributes);
    assert_eq!(provisioned.state, volume.state);
    assert_eq!(provisioned.events, volume.events);
    let state = fixture.plugin.0.lock().unwrap();
    assert_eq!(state.creates.len(), 2);
    assert_eq!(state.creates[0], state.creates[1]);
    assert_eq!(state.creates[0].name, volume.id());
    assert_eq!(state.creates[0].parameters, volume.parameters);
    assert_eq!(
        state.creates[0]
            .capacity_range
            .as_ref()
            .unwrap()
            .required_bytes,
        512
    );
    assert_eq!(
        state.creates[0].volume_capabilities,
        vec![volume_capability(&volume)]
    );
}

#[tokio::test]
async fn client_options_are_not_forwarded_as_backend_parameters() {
    let fixture = Fixture::tcp().await;
    let mut volume = volume();
    // Future experimental options remain separate even if a key resembles CSI.
    volume.attributes.parameters = HashMap::from([
        ("server".into(), "client-value".into()),
        ("experimental-feature".into(), "enabled".into()),
    ]);
    let provisioned = fixture.client.provision(&volume).await.unwrap();
    assert_eq!(provisioned.attributes, volume.attributes);
    assert_eq!(provisioned.parameters, volume.parameters);
    let state = fixture.plugin.0.lock().unwrap();
    assert_eq!(state.creates[0].parameters, volume.parameters);
    assert_eq!(state.creates[0].parameters["server"], "NfsServer");
    assert!(!state.creates[0]
        .parameters
        .contains_key("experimental-feature"));
}

#[tokio::test]
async fn changed_driver_identity_blocks_create_and_delete() {
    let fixture = Fixture::tcp().await;
    let mut volume = volume();
    volume.volume_handle = Some("opaque#Handle".into());
    fixture.plugin.0.lock().unwrap().name = "other.csi.io".into();
    assert!(fixture.client.provision(&volume).await.is_err());
    assert!(fixture.client.delete(&volume).await.is_err());
    let state = fixture.plugin.0.lock().unwrap();
    assert!(state.creates.is_empty());
    assert!(state.deletes.is_empty());
}

#[tokio::test]
async fn invalid_created_volume_or_rejected_capability_never_reports_ready() {
    let fixture = Fixture::tcp().await;
    let volume = volume();
    fixture.plugin.0.lock().unwrap().handle.clear();
    assert!(fixture.client.provision(&volume).await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.handle = "handle".into();
        state.capacity = -1;
    }
    assert!(fixture.client.provision(&volume).await.is_err());
    fixture.plugin.0.lock().unwrap().capacity = 1;
    assert!(fixture.client.provision(&volume).await.is_err());
    {
        let mut state = fixture.plugin.0.lock().unwrap();
        state.capacity = 1024;
        state.confirm = false;
    }
    assert!(fixture.client.provision(&volume).await.is_err());
    let mut volume = volume;
    volume.attributes.capacity_bytes = Some(i64::MAX as u64 + 1);
    assert!(matches!(
        fixture.client.provision(&volume).await,
        Err(FlameError::InvalidConfig(_))
    ));
}

#[tokio::test]
async fn invalid_create_input_fails_before_connecting_for_provision_and_recovery() {
    let client = CsiController::new("unix:///unused/controller.sock").unwrap();
    let mut invalid_name = volume();
    invalid_name.attributes.name = "../invalid".into();
    let mut invalid_capacity = volume();
    invalid_capacity.attributes.capacity_bytes = Some(i64::MAX as u64 + 1);
    let mut invalid_identity = volume();
    invalid_identity.id.clear();
    for invalid in [invalid_name, invalid_capacity, invalid_identity] {
        assert!(matches!(
            client.provision(&invalid).await,
            Err(FlameError::InvalidConfig(_))
        ));
        assert!(matches!(
            client.recover(&invalid).await,
            Err(FlameError::InvalidConfig(_))
        ));
        assert!(client.channel.get().is_none());
    }
}

#[tokio::test]
async fn readonly_and_unknown_capacity_are_preserved() {
    let fixture = Fixture::tcp().await;
    let mut volume = volume();
    volume.attributes.read_only = true;
    volume.attributes.capacity_bytes = None;
    fixture.plugin.0.lock().unwrap().capacity = 0;
    let result = fixture.client.provision(&volume).await.unwrap();
    assert_eq!(result.capacity_bytes, None);
    let state = fixture.plugin.0.lock().unwrap();
    let request = &state.creates[0];
    assert!(request.capacity_range.is_none());
    assert_eq!(
        request.volume_capabilities[0]
            .access_mode
            .as_ref()
            .unwrap()
            .mode,
        csi::volume_capability::access_mode::Mode::MultiNodeReaderOnly as i32
    );
}

#[tokio::test]
async fn delete_retries_exact_handle_and_preserves_uncertain_failure() {
    let fixture = Fixture::tcp().await;
    let mut volume = volume();
    assert!(fixture.client.delete(&volume).await.is_err());
    volume.volume_handle = Some("opaque#Handle".into());
    fixture.plugin.0.lock().unwrap().delete_error = Some(Code::Unavailable);
    assert!(fixture.client.delete(&volume).await.is_err());
    fixture.client.delete(&volume).await.unwrap();
    let state = fixture.plugin.0.lock().unwrap();
    assert_eq!(state.deletes.len(), 2);
    assert_eq!(state.deletes[0], state.deletes[1]);
    assert_eq!(state.deletes[0].volume_id, "opaque#Handle");
}

#[tokio::test]
async fn identity_deadline_is_bounded() {
    let mut fixture = Fixture::tcp().await;
    fixture.client.timeout = Duration::from_millis(40);
    fixture.plugin.0.lock().unwrap().delay = Duration::from_secs(1);
    let error = tokio::time::timeout(Duration::from_secs(1), fixture.client.identity())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, FlameError::Network(_)));
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_connects_to_identity_and_controller() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("node.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let incoming = futures::stream::unfold(listener, |listener| async move {
        let (socket, _) = listener.accept().await.ok()?;
        Some((Ok::<_, std::io::Error>(socket), listener))
    });
    let plugin = Plugin::default();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(csi::identity_server::IdentityServer::new(plugin.clone()))
            .add_service(csi::controller_server::ControllerServer::new(plugin))
            .serve_with_incoming(Box::pin(incoming)),
    );
    let result = CsiController::new(&format!("unix://{}", path.display()))
        .unwrap()
        .provision(&volume())
        .await;
    server.abort();
    assert_eq!(
        result.unwrap().driver_name.as_deref(),
        Some("nfs.csi.k8s.io")
    );
}

#[tokio::test]
async fn deletion_recovers_handle_despite_failed_readiness_validation() {
    // Each failure happens after CreateVolume has returned an actual handle.
    // Cleanup must not repeat the failing workload-readiness gate.
    for failure in [
        "capability",
        "small-capacity",
        "negative-capacity",
        "topology",
    ] {
        let fixture = Fixture::tcp().await;
        {
            let mut state = fixture.plugin.0.lock().unwrap();
            match failure {
                "capability" => state.confirm = false,
                "small-capacity" => state.capacity = 1,
                "negative-capacity" => state.capacity = -1,
                "topology" => state.returned_topology = true,
                _ => unreachable!(),
            }
        }
        let mut volume = volume();
        assert!(
            fixture.client.provision(&volume).await.is_err(),
            "{failure}"
        );
        volume.state = common::apis::VolumeState::Deleting;
        let recovered = fixture.client.recover(&volume).await.unwrap();
        assert_eq!(recovered.volume_handle.as_deref(), Some("opaque#Handle"));
        assert_eq!(recovered.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
        assert_eq!(recovered.id, volume.id);
        assert_eq!(recovered.volume_context["server"], "NfsServer");
        assert_eq!(recovered.attributes, volume.attributes);
        assert_eq!(recovered.state, volume.state);
        assert_eq!(recovered.events, volume.events);
        assert_ne!(recovered.capacity_bytes, Some(0));
        if failure == "negative-capacity" {
            assert!(recovered.capacity_bytes.is_none());
        }
        volume.volume_handle = recovered.volume_handle;
        volume.volume_context = recovered.volume_context;
        volume.capacity_bytes = recovered.capacity_bytes;
        fixture.client.delete(&volume).await.unwrap();
        let state = fixture.plugin.0.lock().unwrap();
        assert_eq!(state.creates.len(), 2);
        assert_eq!(state.creates[0], state.creates[1]);
        assert_eq!(state.creates[1].name, volume.id());
        assert_eq!(state.deletes[0].volume_id, "opaque#Handle");
        assert_eq!(state.validations, usize::from(failure == "capability"));
    }
}
