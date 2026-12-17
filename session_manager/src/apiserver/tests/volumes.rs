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
use common::apis::{Volume, VolumeAttributes};

fn attributes(name: &str) -> VolumeAttributes {
    VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: Default::default(),
        capacity_bytes: None,
        read_only: false,
    }
}

async fn service() -> (Flame, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let mut context = common::ctx::FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", directory.path().display());
    context.cluster.volumes.insert(
        "nfs".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: "unix:///unused/controller.sock".into(),
            parameters: Default::default(),
        },
    );
    (service_with_context(context).await, directory)
}

async fn service_with_context(context: common::ctx::FlameClusterContext) -> Flame {
    let storage = crate::storage::new_ptr(&context).await.unwrap();
    let controller = crate::controller::new_ptr(storage);
    Flame {
        controller,
        cluster_default_resreq: None,
    }
}

async fn create(flame: &Flame, attributes: VolumeAttributes) -> Result<rpc::Volume, Status> {
    Frontend::create_volume(
        flame,
        Request::new(rpc::CreateVolumeRequest {
            attributes: Some((&attributes).into()),
        }),
    )
    .await
    .map(tonic::Response::into_inner)
}

#[tokio::test]
async fn volume_create_persists_pending_intent_without_contacting_csi() {
    let (flame, directory) = service().await;
    let mut requested = attributes("DATA");
    requested.capacity_bytes = Some(i64::MAX as u64);
    let created = create(&flame, requested.clone()).await.unwrap();
    assert_eq!(created.attributes.as_ref().unwrap().name, "data");
    assert_eq!(created.state, rpc::VolumeState::Provisioning as i32);
    assert!(created.volume_handle.is_none());
    assert!(created.driver_name.is_none());
    let persisted: Volume =
        serde_json::from_slice(&std::fs::read(directory.path().join("volumes/data.json")).unwrap())
            .unwrap();
    assert_eq!(persisted.id, created.id);
    assert_eq!(persisted.state, apis::VolumeState::Provisioning);

    requested.name = "data".into();
    let duplicate = create(&flame, requested.clone()).await.unwrap();
    assert_eq!(duplicate.id, created.id);
    requested.read_only = true;
    assert_eq!(
        create(&flame, requested.clone()).await.unwrap_err().code(),
        tonic::Code::AlreadyExists
    );
    Frontend::delete_volume(
        &flame,
        Request::new(rpc::DeleteVolumeRequest {
            name: "data".into(),
        }),
    )
    .await
    .unwrap();
    Frontend::delete_volume(
        &flame,
        Request::new(rpc::DeleteVolumeRequest {
            name: "DATA".into(),
        }),
    )
    .await
    .unwrap();
    assert!(flame.controller.get_volume("data").await.unwrap().is_some());
    requested.read_only = false;
    assert_eq!(
        create(&flame, requested).await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
}

#[tokio::test]
async fn volume_create_rejects_invalid_attributes_before_reserving_names() {
    let (flame, _directory) = service().await;
    let mut requests = vec![attributes("../invalid")];
    let mut invalid_driver = attributes("invalid-driver");
    invalid_driver.driver = "../nfs".into();
    requests.push(invalid_driver);
    for capacity in [0, i64::MAX as u64 + 1, u64::MAX] {
        let mut invalid_capacity = attributes(&format!("capacity-{capacity}"));
        invalid_capacity.capacity_bytes = Some(capacity);
        requests.push(invalid_capacity);
    }
    for request in requests {
        assert_eq!(
            create(&flame, request).await.unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }
    assert!(flame
        .controller
        .list_volumes(None)
        .await
        .unwrap()
        .is_empty());
    create(&flame, attributes("invalid-driver")).await.unwrap();
}

async fn assert_driver_initialization_failure(
    flame: &Flame,
    directory: &std::path::Path,
    requested: VolumeAttributes,
) {
    let volumes = crate::volumes::VolumeManager::new(flame.controller.clone());
    let created = create(flame, requested.clone()).await.unwrap();
    assert_eq!(created.state, rpc::VolumeState::Provisioning as i32);
    assert!(created.volume_handle.is_none());
    assert!(created.driver_name.is_none());
    let path = directory.join("volumes/data.json");
    let persisted: Volume = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(persisted.id, created.id);
    assert_eq!(persisted.attributes, requested);
    assert_eq!(persisted.state, apis::VolumeState::Provisioning);
    assert!(persisted.events.is_empty());
    assert_eq!(
        create(flame, requested.clone()).await.unwrap().id,
        created.id
    );

    for attempts in 1..=2 {
        volumes.reconcile_once().await.unwrap();
        let failed = flame.controller.get_volume("data").await.unwrap().unwrap();
        assert_eq!(failed.id, created.id);
        assert_eq!(failed.state, apis::VolumeState::Failed);
        assert!(failed.volume_handle.is_none());
        assert!(failed.driver_name.is_none());
        assert_eq!(failed.events.len(), attempts);
        for event in &failed.events {
            assert_eq!(event.code, 2001);
            assert_eq!(
                event.message.as_deref(),
                Some("Volume driver initialization failed")
            );
        }
        let persisted: Volume = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        // Events are stored separately from the volume metadata snapshot.
        assert_eq!(
            persisted,
            Volume {
                events: vec![],
                ..failed
            }
        );

        let found = Frontend::get_volume(
            flame,
            Request::new(rpc::GetVolumeRequest {
                name: "DATA".into(),
            }),
        )
        .await
        .unwrap()
        .into_inner();
        assert_eq!(found.id, created.id);
        assert_eq!(found.state, rpc::VolumeState::Failed as i32);
        assert_eq!(found.events.len(), attempts);
        let listed = Frontend::list_volumes(
            flame,
            Request::new(rpc::ListVolumesRequest {
                names: vec![],
                paging: None,
            }),
        )
        .await
        .unwrap()
        .into_inner();
        assert_eq!(listed.volumes.len(), 1);
        assert_eq!(listed.volumes[0], found);
        assert_eq!(
            create(flame, requested.clone()).await.unwrap().id,
            created.id
        );
        let mut conflicting = requested.clone();
        conflicting.read_only = true;
        assert_eq!(
            create(flame, conflicting).await.unwrap_err().code(),
            tonic::Code::AlreadyExists
        );
    }

    Frontend::delete_volume(
        flame,
        Request::new(rpc::DeleteVolumeRequest {
            name: "DATA".into(),
        }),
    )
    .await
    .unwrap();
    volumes.reconcile_once().await.unwrap();
    let deleting = flame.controller.get_volume("data").await.unwrap().unwrap();
    assert_eq!(deleting.id, created.id);
    assert_eq!(deleting.state, apis::VolumeState::Deleting);
    assert_eq!(deleting.events.len(), 3);
    assert_eq!(deleting.events[2].code, 2001);
    assert_eq!(
        deleting.events[2].message.as_deref(),
        Some("Volume driver initialization failed")
    );
    let persisted: Volume = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        persisted,
        Volume {
            events: vec![],
            ..deleting
        }
    );
    assert_eq!(
        create(flame, requested).await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
}

#[tokio::test]
async fn volume_create_accepts_invalid_endpoints_and_reconciliation_records_safe_failures() {
    for endpoint in [
        "not-a-url",
        "http://127.0.0.1:1",
        "unix:///",
        "tcp://127.0.0.1:0",
        "tcp://user:password@127.0.0.1:1",
        "tcp://127.0.0.1:1?token=secret",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let mut context = common::ctx::FlameClusterContext::default();
        context.cluster.storage = format!("fs://{}", directory.path().display());
        context.cluster.volumes.insert(
            "nfs".into(),
            common::ctx::FlameVolumeDriver {
                endpoint: endpoint.into(),
                parameters: Default::default(),
            },
        );
        let flame = service_with_context(context).await;
        assert_driver_initialization_failure(&flame, directory.path(), attributes("data")).await;
    }
}

#[tokio::test]
async fn volume_create_accepts_missing_driver_and_reconciliation_records_safe_failures() {
    let (flame, directory) = service().await;
    let mut requested = attributes("data");
    requested.driver = "missing".into();
    assert_driver_initialization_failure(&flame, directory.path(), requested).await;
}

#[tokio::test]
async fn volume_create_accepts_none_storage_intent_without_contacting_csi() {
    let mut context = common::ctx::FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", tempfile::tempdir().unwrap().keep().display());
    context.cluster.volumes.insert(
        "nfs".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: "unix:///unused/controller.sock".into(),
            parameters: Default::default(),
        },
    );
    let flame = service_with_context(context).await;
    // This endpoint is deliberately unavailable: accepting intent must not
    // depend on a CSI connection, including with in-memory metadata storage.
    let created = create(&flame, attributes("DATA")).await.unwrap();
    assert_eq!(created.attributes.as_ref().unwrap().name, "data");
    assert_eq!(created.state, rpc::VolumeState::Provisioning as i32);
    assert!(created.volume_handle.is_none());
    assert!(created.driver_name.is_none());
    let stored = flame.controller.get_volume("data").await.unwrap().unwrap();
    assert_eq!(stored.id, created.id);
    assert_eq!(stored.state, apis::VolumeState::Provisioning);
    assert_eq!(
        create(&flame, attributes("Data")).await.unwrap().id,
        created.id
    );

    let found = Frontend::get_volume(
        &flame,
        Request::new(rpc::GetVolumeRequest {
            name: "DATA".into(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(found.id, created.id);
    let listed = Frontend::list_volumes(
        &flame,
        Request::new(rpc::ListVolumesRequest {
            names: vec![],
            paging: None,
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(listed.volumes.len(), 1);
    assert_eq!(listed.volumes[0].id, created.id);

    Frontend::delete_volume(
        &flame,
        Request::new(rpc::DeleteVolumeRequest {
            name: "DATA".into(),
        }),
    )
    .await
    .unwrap();
    let deleting = flame.controller.get_volume("data").await.unwrap().unwrap();
    assert_eq!(deleting.id, created.id);
    assert_eq!(deleting.state, apis::VolumeState::Deleting);
    assert!(deleting.volume_handle.is_none());
    assert!(deleting.driver_name.is_none());
}

#[tokio::test]
async fn volume_handlers_use_existing_frontend_validation_and_status_mapping() {
    let (flame, _directory) = service().await;
    assert_eq!(
        Frontend::create_volume(
            &flame,
            Request::new(rpc::CreateVolumeRequest { attributes: None })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        Frontend::get_volume(
            &flame,
            Request::new(rpc::GetVolumeRequest {
                name: "../invalid".into()
            })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        Frontend::get_volume(
            &flame,
            Request::new(rpc::GetVolumeRequest {
                name: "missing".into()
            })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::NotFound
    );
    assert_eq!(
        Frontend::delete_volume(
            &flame,
            Request::new(rpc::DeleteVolumeRequest {
                name: "../invalid".into()
            })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        Frontend::delete_volume(
            &flame,
            Request::new(rpc::DeleteVolumeRequest {
                name: "missing".into()
            })
        )
        .await
        .unwrap()
        .into_inner()
        .return_code,
        0
    );
    let mut volume = Volume::new(attributes("data"));
    volume.state = apis::VolumeState::Ready;
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some("opaque-handle".into());
    let volume = flame
        .controller
        .storage()
        .create_volume(&volume)
        .await
        .unwrap();
    flame
        .controller
        .storage()
        .create_session(apis::SessionAttributes {
            recoverable: true,
            id: uuid::Uuid::new_v4().to_string(),
            application: "app".into(),
            volumes: std::collections::HashMap::from([(
                "data".into(),
                apis::VolumeMount {
                    source: None,
                    mount_path: "/data".into(),
                    read_only: false,
                },
            )]),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        Frontend::delete_volume(
            &flame,
            Request::new(rpc::DeleteVolumeRequest {
                name: "data".into()
            })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    let found = Frontend::get_volume(
        &flame,
        Request::new(rpc::GetVolumeRequest {
            name: "DATA".into(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(found.id, volume.id);
    assert_eq!(found.state, rpc::VolumeState::Ready as i32);
}

#[tokio::test]
async fn volume_list_uses_filtered_storage_pages_and_shared_validation() {
    let (flame, _directory) = service().await;
    for name in ["gamma", "alpha", "beta"] {
        flame
            .controller
            .storage()
            .create_volume(&Volume::new(attributes(name)))
            .await
            .unwrap();
    }
    let response = Frontend::list_volumes(
        &flame,
        Request::new(rpc::ListVolumesRequest {
            names: vec!["GAMMA".into(), "ALPHA".into(), "alpha".into()],
            paging: Some(rpc::Paging {
                limit: 1,
                number: 2,
                total: Some(999),
            }),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(response.volumes.len(), 1);
    assert_eq!(
        response.volumes[0].attributes.as_ref().unwrap().name,
        "gamma"
    );
    assert_eq!(response.paging.unwrap().total, Some(2));
    let missing = Frontend::list_volumes(
        &flame,
        Request::new(rpc::ListVolumesRequest {
            names: vec!["missing".into()],
            paging: None,
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert!(missing.volumes.is_empty());
    for request in [
        rpc::ListVolumesRequest {
            names: vec!["../invalid".into()],
            paging: None,
        },
        rpc::ListVolumesRequest {
            names: vec![],
            paging: Some(rpc::Paging {
                limit: 1001,
                number: 1,
                total: None,
            }),
        },
    ] {
        assert_eq!(
            Frontend::list_volumes(&flame, Request::new(request))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
    }
}

#[tokio::test]
async fn bind_response_requires_current_volume_reservation() {
    use self::rpc::backend_server::Backend;

    let (flame, _directory) = service().await;
    let storage = flame.controller.storage();
    flame
        .controller
        .register_application("volume-app".into(), apis::ApplicationAttributes::default())
        .await
        .unwrap();
    let volume = storage
        .create_volume(&Volume::new(attributes("data")))
        .await
        .unwrap();
    let session = flame
        .controller
        .create_session(apis::SessionAttributes {
            recoverable: true,
            id: uuid::Uuid::new_v4().to_string(),
            application: "volume-app".into(),
            resreq: Some(apis::ResourceRequirement::default()),
            volumes: std::collections::HashMap::from([(
                "data".into(),
                apis::VolumeMount {
                    mount_path: "/data".into(),
                    read_only: false,
                    source: None,
                },
            )]),
            ..Default::default()
        })
        .await
        .unwrap();
    storage
        .register_node(&apis::Node {
            name: "volume-node".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut executor = storage
        .create_executor("volume-node".into(), session.id.clone())
        .await
        .unwrap();
    executor.ssn_id = Some(session.id.clone());
    for state in [
        apis::ExecutorState::Binding,
        apis::ExecutorState::Bound,
        apis::ExecutorState::Unbinding,
    ] {
        executor.state = state;
        storage.update_executor(&executor).await.unwrap();
        let response = Backend::bind_executor(
            &flame,
            Request::new(rpc::BindExecutorRequest {
                executor_id: executor.id.clone(),
            }),
        )
        .await
        .unwrap()
        .into_inner();
        assert_eq!(response.session.unwrap().metadata.unwrap().id, session.id);
        assert_eq!(response.volumes.len(), 1);
        assert_eq!(response.volumes[0].id, volume.id);
    }
    for state in [apis::ExecutorState::Binding, apis::ExecutorState::Bound] {
        executor.state = state;
        executor.volumes.clear();
        storage.update_executor(&executor).await.unwrap();
        let error = Backend::bind_executor(
            &flame,
            Request::new(rpc::BindExecutorRequest {
                executor_id: executor.id.clone(),
            }),
        )
        .await
        .unwrap_err();
        assert!(error.message().contains("executor binding changed"));
    }
}

#[tokio::test]
async fn volume_create_persists_backend_parameters_without_exposing_them_in_attributes() {
    let directory = tempfile::tempdir().unwrap();
    let mut context = common::ctx::FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", directory.path().display());
    let backend_parameters: std::collections::HashMap<String, String> = [
        ("server".into(), "nfs.internal".into()),
        ("share".into(), "/export".into()),
        ("onDelete".into(), "retain".into()),
    ]
    .into();
    context.cluster.volumes.insert(
        "nfs".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: "unix:///unused/controller.sock".into(),
            parameters: backend_parameters.clone(),
        },
    );
    let flame = service_with_context(context).await;
    for key in [
        "server",
        "share",
        "mountPermissions",
        "onDelete",
        "unknown-experiment",
    ] {
        let mut requested = attributes("media");
        requested
            .parameters
            .insert(key.into(), "client-value".into());
        assert_eq!(
            create(&flame, requested).await.unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
        assert!(flame
            .controller
            .get_volume("media")
            .await
            .unwrap()
            .is_none());
    }
    let mut request = attributes("media");
    request.driver.clear();
    let created = create(&flame, request.clone()).await.unwrap();
    assert_eq!(created.attributes.as_ref().unwrap().driver, "nfs");
    assert!(created.attributes.as_ref().unwrap().parameters.is_empty());
    let stored = flame.controller.get_volume("media").await.unwrap().unwrap();
    assert!(stored.attributes.parameters.is_empty());
    assert_eq!(stored.parameters, backend_parameters);
    let fetched = Frontend::get_volume(
        &flame,
        Request::new(rpc::GetVolumeRequest {
            name: "media".into(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert!(fetched.attributes.as_ref().unwrap().parameters.is_empty());
    let listed = Frontend::list_volumes(&flame, Request::new(rpc::ListVolumesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.volumes.len(), 1);
    assert!(listed.volumes[0]
        .attributes
        .as_ref()
        .unwrap()
        .parameters
        .is_empty());
    assert_eq!(create(&flame, request).await.unwrap().id, created.id);
}
