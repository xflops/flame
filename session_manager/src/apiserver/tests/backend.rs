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

use super::super::Flame;
use ::rpc::flame::v1::{self as rpc, backend_server::BackendServer};
use tonic::Code;

#[tokio::test]
async fn registration_reports_inventory_mismatch_in_result() {
    let config = common::ctx::FlameClusterContext {
        cluster: common::ctx::FlameCluster {
            storage: format!("fs://{}", tempfile::tempdir().unwrap().keep().display()),
            ..Default::default()
        },
        ..Default::default()
    };
    let storage = crate::storage::new_ptr(&config).await.unwrap();
    let controller = crate::controller::new_ptr(storage.clone());
    let flame = Flame {
        controller: controller.clone(),
        cluster_default_resreq: None,
    };
    let node = common::apis::Node {
        name: "stale-node".into(),
        allocatable: common::apis::ResourceRequirement {
            cpu: 8,
            memory: 16384,
            gpu: 0,
        },
        ..Default::default()
    };
    storage.register_node(&node).await.unwrap();
    controller
        .register_application("test-app".into(), Default::default())
        .await
        .unwrap();
    controller
        .create_session(common::apis::SessionAttributes {
            recoverable: true,
            id: "test-session".into(),
            application: "test-app".into(),
            resreq: Some(common::apis::ResourceRequirement {
                cpu: 1,
                memory: 1024,
                gpu: 0,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let known = storage
        .create_executor(node.name.clone(), "test-session".into())
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let incoming = futures::stream::unfold(listener, |listener| async move {
        let (socket, _) = listener.accept().await.ok()?;
        Some((Ok::<_, std::io::Error>(socket), listener))
    });
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(BackendServer::new(flame))
            .serve_with_incoming(Box::pin(incoming)),
    );
    let mut client = rpc::backend_client::BackendClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let initial_state = storage.get_node(&node.name).unwrap().unwrap().state;
    for metadata in [None, Some(rpc::Metadata::default())] {
        let status = client
            .register_node(rpc::RegisterNodeRequest {
                node: Some(node.clone().into()),
                executors: vec![rpc::Executor {
                    metadata,
                    ..Default::default()
                }],
            })
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument);
        assert!(controller.get_executor(known.id.clone()).is_ok());
        assert_eq!(
            storage.get_node(&node.name).unwrap().unwrap().state,
            initial_state
        );
    }
    let mut known_wire: rpc::Executor = known.clone().into();
    known_wire.spec = None;
    known_wire.status = Some(rpc::ExecutorStatus {
        state: i32::MAX,
        ..Default::default()
    });
    let stale = rpc::Executor {
        metadata: Some(rpc::Metadata {
            id: "stale-id".into(),
            name: String::new(),
            version: None,
        }),
        ..Default::default()
    };
    let result = client
        .register_node(rpc::RegisterNodeRequest {
            node: Some(node.into()),
            executors: vec![known_wire, stale],
        })
        .await
        .unwrap()
        .into_inner();
    server.abort();
    assert_eq!(
        result.return_code,
        rpc::RegisterNodeResult::InventoryMismatch as i32
    );
    assert!(controller.get_executor(known.id).is_err());
}

#[tokio::test]
async fn mismatch_closes_established_watch_without_another_heartbeat() {
    let config = common::ctx::FlameClusterContext {
        cluster: common::ctx::FlameCluster {
            storage: format!("fs://{}", tempfile::tempdir().unwrap().keep().display()),
            ..Default::default()
        },
        ..Default::default()
    };
    let storage = crate::storage::new_ptr(&config).await.unwrap();
    let controller = crate::controller::new_ptr(storage);
    let flame = Flame {
        controller: controller.clone(),
        cluster_default_resreq: None,
    };
    let node = common::apis::Node {
        name: "mismatch-stream-node".into(),
        ..Default::default()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let incoming = futures::stream::unfold(listener, |listener| async move {
        let (socket, _) = listener.accept().await.ok()?;
        Some((Ok::<_, std::io::Error>(socket), listener))
    });
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(BackendServer::new(flame))
            .serve_with_incoming(Box::pin(incoming)),
    );
    let mut client = rpc::backend_client::BackendClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    client
        .register_node(rpc::RegisterNodeRequest {
            node: Some(node.clone().into()),
            executors: vec![],
        })
        .await
        .unwrap();

    let (requests, receive) = tokio::sync::mpsc::channel(1);
    requests
        .send(rpc::WatchNodeRequest {
            heartbeat: Some(rpc::NodeHeartbeat {
                node_name: node.name.clone(),
                status: None,
            }),
        })
        .await
        .unwrap();
    let mut stream = client
        .watch_node(tokio_stream::wrappers::ReceiverStream::new(receive))
        .await
        .unwrap()
        .into_inner();
    let ack = tokio::time::timeout(std::time::Duration::from_secs(2), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        ack.response,
        Some(rpc::watch_node_response::Response::Ack(_))
    ));

    let result = client
        .register_node(rpc::RegisterNodeRequest {
            node: Some(node.into()),
            executors: vec![rpc::Executor {
                metadata: Some(rpc::Metadata {
                    id: "unknown".into(),
                    name: String::new(),
                    version: None,
                }),
                ..Default::default()
            }],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        result.return_code,
        rpc::RegisterNodeResult::InventoryMismatch as i32
    );
    let connection = controller
        .get_node_connection("mismatch-stream-node")
        .await
        .unwrap();
    assert_eq!(
        *stdng::lock_ptr!(connection).unwrap().state(),
        crate::model::ConnectionState::Draining
    );
    assert_eq!(
        controller
            .get_node("mismatch-stream-node")
            .unwrap()
            .unwrap()
            .state,
        common::apis::NodeState::NotReady
    );
    // Keep requests alive and send no additional heartbeat: cancellation itself
    // must close the response instead of waiting for heartbeat timeout.
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), stream.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    let result = client
        .register_node(rpc::RegisterNodeRequest {
            node: Some(
                common::apis::Node {
                    name: "mismatch-stream-node".into(),
                    ..Default::default()
                }
                .into(),
            ),
            executors: vec![],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(result.return_code, rpc::RegisterNodeResult::Ok as i32);
    assert_eq!(
        controller
            .get_node("mismatch-stream-node")
            .unwrap()
            .unwrap()
            .state,
        common::apis::NodeState::Ready
    );
    server.abort();
}
