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
use common::apis::{Volume, VolumeAttributes, VolumeState};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tonic::{Request, Response, Status};

#[derive(Clone, Default)]
struct Plugin(Arc<Mutex<State>>);
#[derive(Default)]
struct State {
    wrong_identity: bool,
    topology: bool,
    staging: bool,
    unavailable: bool,
    publishes: Vec<csi::NodePublishVolumeRequest>,
    unpublishes: Vec<csi::NodeUnpublishVolumeRequest>,
}

#[tonic::async_trait]
impl csi::identity_server::Identity for Plugin {
    async fn get_plugin_info(
        &self,
        _: Request<csi::GetPluginInfoRequest>,
    ) -> Result<Response<csi::GetPluginInfoResponse>, Status> {
        if self.0.lock().unwrap().unavailable {
            return Err(Status::unavailable("driver temporarily unavailable"));
        }
        Ok(Response::new(csi::GetPluginInfoResponse {
            name: if self.0.lock().unwrap().wrong_identity {
                "other.csi.io"
            } else {
                "nfs.csi.k8s.io"
            }
            .into(),
            vendor_version: "test".into(),
            ..Default::default()
        }))
    }
    async fn get_plugin_capabilities(
        &self,
        _: Request<csi::GetPluginCapabilitiesRequest>,
    ) -> Result<Response<csi::GetPluginCapabilitiesResponse>, Status> {
        Ok(Response::new(csi::GetPluginCapabilitiesResponse {
            capabilities: if self.0.lock().unwrap().topology {
                vec![csi::PluginCapability {
                r#type: Some(csi::plugin_capability::Type::Service(csi::plugin_capability::Service {
                    r#type: csi::plugin_capability::service::Type::VolumeAccessibilityConstraints as i32,
                }))
            }]
            } else {
                vec![]
            },
        }))
    }
    async fn probe(
        &self,
        _: Request<csi::ProbeRequest>,
    ) -> Result<Response<csi::ProbeResponse>, Status> {
        Ok(Response::new(csi::ProbeResponse { ready: Some(true) }))
    }
}

#[tonic::async_trait]
impl csi::node_server::Node for Plugin {
    async fn node_get_capabilities(
        &self,
        _: Request<csi::NodeGetCapabilitiesRequest>,
    ) -> Result<Response<csi::NodeGetCapabilitiesResponse>, Status> {
        Ok(Response::new(csi::NodeGetCapabilitiesResponse {
            capabilities: if self.0.lock().unwrap().staging {
                vec![csi::NodeServiceCapability {
                    r#type: Some(csi::node_service_capability::Type::Rpc(
                        csi::node_service_capability::Rpc {
                            r#type: csi::node_service_capability::rpc::Type::StageUnstageVolume
                                as i32,
                        },
                    )),
                }]
            } else {
                vec![]
            },
        }))
    }
    async fn node_get_info(
        &self,
        _: Request<csi::NodeGetInfoRequest>,
    ) -> Result<Response<csi::NodeGetInfoResponse>, Status> {
        Ok(Response::new(csi::NodeGetInfoResponse {
            node_id: "node-test".into(),
            ..Default::default()
        }))
    }
    async fn node_publish_volume(
        &self,
        request: Request<csi::NodePublishVolumeRequest>,
    ) -> Result<Response<csi::NodePublishVolumeResponse>, Status> {
        self.0.lock().unwrap().publishes.push(request.into_inner());
        Ok(Response::new(csi::NodePublishVolumeResponse {}))
    }
    async fn node_unpublish_volume(
        &self,
        request: Request<csi::NodeUnpublishVolumeRequest>,
    ) -> Result<Response<csi::NodeUnpublishVolumeResponse>, Status> {
        self.0
            .lock()
            .unwrap()
            .unpublishes
            .push(request.into_inner());
        Ok(Response::new(csi::NodeUnpublishVolumeResponse {}))
    }
    async fn node_stage_volume(
        &self,
        _: Request<csi::NodeStageVolumeRequest>,
    ) -> Result<Response<csi::NodeStageVolumeResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn node_unstage_volume(
        &self,
        _: Request<csi::NodeUnstageVolumeRequest>,
    ) -> Result<Response<csi::NodeUnstageVolumeResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn node_get_volume_stats(
        &self,
        _: Request<csi::NodeGetVolumeStatsRequest>,
    ) -> Result<Response<csi::NodeGetVolumeStatsResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn node_expand_volume(
        &self,
        _: Request<csi::NodeExpandVolumeRequest>,
    ) -> Result<Response<csi::NodeExpandVolumeResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
async fn server(plugin: Plugin) -> (String, Server) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let incoming = futures_util::stream::unfold(listener, |listener| async {
        Some((listener.accept().await.map(|(stream, _)| stream), listener))
    });
    let task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(csi::identity_server::IdentityServer::new(plugin.clone()))
            .add_service(csi::node_server::NodeServer::new(plugin))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    (format!("tcp://{address}"), Server(task))
}

#[tokio::test]
async fn csi_publish_transmits_backend_identity_context_access_and_stable_cleanup_target() {
    let plugin = Plugin::default();
    let (endpoint, _server) = server(plugin.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let node = super::super::connect(&endpoint).unwrap();
    let target = directory.path().join("publication-target");
    let mut volume = Volume::new(VolumeAttributes {
        name: "workspace".into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    });
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some("opaque#Handle".into());
    volume.volume_context = [("share".into(), "/export/workspace".into())].into();
    volume.state = VolumeState::Ready;
    node.publish(&volume, &target, true).await.unwrap();
    {
        let state = plugin.0.lock().unwrap();
        let request = &state.publishes[0];
        assert_eq!(request.volume_id, "opaque#Handle");
        assert_eq!(request.volume_context, volume.volume_context);
        assert!(request.readonly);
        assert_eq!(request.target_path, target.to_str().unwrap());
        assert!(request.staging_target_path.is_empty());
        assert!(matches!(
            request.volume_capability.as_ref().unwrap().access_type,
            Some(csi::volume_capability::AccessType::Mount(_))
        ));
    }
    plugin.0.lock().unwrap().wrong_identity = true;
    assert!(node.unpublish(&volume, &target).await.is_err());
    assert!(plugin.0.lock().unwrap().unpublishes.is_empty());
    plugin.0.lock().unwrap().wrong_identity = false;
    node.unpublish(&volume, &target).await.unwrap();
    let state = plugin.0.lock().unwrap();
    assert_eq!(state.unpublishes[0].volume_id, "opaque#Handle");
    assert_eq!(state.unpublishes[0].target_path, target.to_str().unwrap());
}

#[tokio::test]
async fn csi_discovery_rejects_topology_and_staging_requirements() {
    let plugin = Plugin::default();
    let (endpoint, _server) = server(plugin.clone()).await;
    let node = CsiNode::new(&endpoint).unwrap();
    assert_eq!(node.identity().await.unwrap(), "nfs.csi.k8s.io");
    plugin.0.lock().unwrap().topology = true;
    assert!(node.identity().await.is_err());
    plugin.0.lock().unwrap().topology = false;
    plugin.0.lock().unwrap().staging = true;
    assert!(node.identity().await.is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_discovery_is_retried_on_the_next_refresh() {
    let healthy = Plugin::default();
    let recovering = Plugin::default();
    recovering.0.lock().unwrap().unavailable = true;
    let (healthy_endpoint, _healthy_server) = server(healthy).await;
    let (recovering_endpoint, _recovering_server) = server(recovering.clone()).await;
    let endpoints = HashMap::from([
        ("healthy".into(), healthy_endpoint),
        ("recovering".into(), recovering_endpoint),
    ]);
    let drivers = crate::volumes::discover(&endpoints).await;
    assert_eq!(
        drivers,
        HashMap::from([("healthy".into(), "nfs.csi.k8s.io".into())])
    );
    recovering.0.lock().unwrap().unavailable = false;
    let drivers = crate::volumes::discover(&endpoints).await;
    assert_eq!(drivers.len(), 2);
    assert_eq!(drivers["recovering"], "nfs.csi.k8s.io");
}
