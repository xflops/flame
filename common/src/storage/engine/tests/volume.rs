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
use crate::apis::{Paging, Volume, VolumeAttributes, VolumeFilter, VolumeMount, VolumeState};
use std::collections::HashMap;

fn record(name: &str) -> Volume {
    Volume::new(VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: [("server".into(), "nfs.internal".into())].into(),
        capacity_bytes: Some(1024),
        read_only: false,
    })
}

async fn check_volume_filter_paging(engine: EnginePtr) {
    for name in ["Zebra", "alpha", "Middle"] {
        engine.create_volume(&record(name)).await.unwrap();
    }
    let all = engine.find_volume_metadata(None).await.unwrap();
    assert!(all.iter().all(|volume| volume.events.is_empty()));
    assert_eq!(
        all.iter().map(|volume| volume.name()).collect::<Vec<_>>(),
        vec!["alpha", "middle", "zebra"]
    );
    assert_eq!(all.paging.total(), Some(3));
    assert_eq!(
        engine
            .find_volume_metadata(Some(&VolumeFilter::new()))
            .await
            .unwrap()
            .items,
        all.items
    );

    let filter = VolumeFilter {
        names: Some(vec![
            "ZEBRA".into(),
            "ALPHA".into(),
            "alpha".into(),
            "missing".into(),
        ]),
        paging: Some(Paging::new().with_limit(1).unwrap().with_number(2).unwrap()),
    };
    let page = engine.find_volume_metadata(Some(&filter)).await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].name(), "zebra");
    assert_eq!(page.paging.total(), Some(2));
    assert_eq!(page.paging.number(), 2);
    assert_eq!(page.paging.limit(), 1);
    let beyond = VolumeFilter {
        paging: Some(Paging::new().with_limit(1).unwrap().with_number(3).unwrap()),
        ..filter
    };
    let page = engine.find_volume_metadata(Some(&beyond)).await.unwrap();
    assert!(page.is_empty());
    assert_eq!(page.paging.total(), Some(2));
    let empty = VolumeFilter {
        names: Some(Vec::new()),
        paging: None,
    };
    assert_eq!(
        engine
            .find_volume_metadata(Some(&empty))
            .await
            .unwrap()
            .paging
            .total(),
        Some(0)
    );
    for name in ["", "../invalid", "a/b"] {
        let invalid = VolumeFilter {
            names: Some(vec![name.into()]),
            paging: None,
        };
        assert!(matches!(
            engine.find_volume_metadata(Some(&invalid)).await,
            Err(FlameError::InvalidConfig(_))
        ));
    }
    let defaults = VolumeFilter::default().with_paging(Paging::new().with_total(999));
    let page = engine.find_volume_metadata(Some(&defaults)).await.unwrap();
    assert_eq!(page.paging.total(), Some(3));
    assert_eq!(page.items, all.items);
    assert_eq!(
        engine.find_volume_metadata(None).await.unwrap().items,
        all.items
    );
}

#[tokio::test]
async fn durable_volume_filtering_and_paging_preserve_full_list_contract() {
    let dir = tempfile::tempdir().unwrap();
    check_volume_filter_paging(
        connect(&format!("fs://{}", dir.path().display()))
            .await
            .unwrap(),
    )
    .await;
}

#[tokio::test]
async fn filesystem_volume_filtering_and_paging_preserve_full_list_contract() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    check_volume_filter_paging(connect(&url).await.unwrap()).await;
}

async fn check_complete_volume_pages(engine: EnginePtr) {
    let count = crate::apis::DEFAULT_LIST_LIMITATION + 5;
    for index in 0..count {
        engine
            .create_volume(&record(&format!("data-{index:03}")))
            .await
            .unwrap();
    }
    let first = engine
        .find_volume_metadata(Some(&VolumeFilter::new().with_paging(Paging::new())))
        .await
        .unwrap();
    assert_eq!(first.len(), crate::apis::DEFAULT_LIST_LIMITATION);
    assert_eq!(first.paging.total(), Some(count as u64));
    let second = engine
        .find_volume_metadata(Some(
            &VolumeFilter::new().with_paging(Paging::new().with_number(2).unwrap()),
        ))
        .await
        .unwrap();
    assert_eq!(second.len(), 5);
    assert_eq!(second[0].name(), "data-100");
    assert_eq!(second.paging.total(), Some(count as u64));
    let all = engine.find_volume_metadata(None).await.unwrap();
    assert_eq!(all.len(), count);
    let mut combined = first.items;
    combined.extend(second.items);
    assert_eq!(combined, all.items);
}

#[tokio::test]
async fn durable_default_volume_pages_cover_every_record_once() {
    let dir = tempfile::tempdir().unwrap();
    check_complete_volume_pages(
        connect(&format!("fs://{}", dir.path().display()))
            .await
            .unwrap(),
    )
    .await;
}

#[tokio::test]
async fn filesystem_default_volume_pages_cover_every_record_once() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    check_complete_volume_pages(connect(&url).await.unwrap()).await;
}

#[tokio::test]
async fn volume_records_survive_restart_preserve_deleting_and_reject_replaced_identity() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let first = connect(&url).await.unwrap();
    let original = first.create_volume(&record("workspace")).await.unwrap();
    let mut changing = original.clone();
    changing.state = VolumeState::Deleting;
    let updated = first.update_volume(&changing).await.unwrap();
    assert_eq!(updated.id, original.id);
    assert_eq!(first.update_volume(&original).await.unwrap(), updated);
    let restarted = connect(&url).await.unwrap();
    assert_eq!(
        restarted.get_volume("workspace").await.unwrap(),
        Some(updated.clone())
    );
    assert_eq!(
        restarted
            .find_volume_metadata(None)
            .await
            .unwrap()
            .items
            .as_slice(),
        std::slice::from_ref(&updated)
    );
    restarted.delete_volume(&updated.id).await.unwrap();
    restarted.delete_volume(&updated.id).await.unwrap();
    let replacement = restarted.create_volume(&record("workspace")).await.unwrap();
    assert_ne!(replacement.id, original.id);
    restarted.delete_volume(&original.id).await.unwrap();
    restarted.delete_volume("workspace").await.unwrap();
    assert!(matches!(
        restarted.update_volume(&original).await,
        Err(FlameError::VersionMismatch(_))
    ));
    assert_eq!(
        restarted.get_volume("workspace").await.unwrap(),
        Some(replacement)
    );
}

#[tokio::test]
async fn volume_names_and_ids_are_unique_and_creation_races_are_serialized() {
    let directory = tempfile::tempdir().unwrap();
    let engine = connect(&format!("fs://{}", directory.path().display()))
        .await
        .unwrap();
    let one = record("workspace");
    let two = record("workspace");
    let (left, right) = tokio::join!(engine.create_volume(&one), engine.create_volume(&two));
    assert_ne!(left.is_ok(), right.is_ok());
    let winner = left.or(right).unwrap();
    let mut duplicate_id = winner.clone();
    duplicate_id.attributes.name = "other".into();
    assert!(matches!(
        engine.create_volume(&duplicate_id).await,
        Err(FlameError::AlreadyExist(_))
    ));
    for invalid in ["", "../workspace", "/workspace", "a/b", ".hidden", "a\\b"] {
        assert!(engine.create_volume(&record(invalid)).await.is_err());
        assert!(engine.get_volume(invalid).await.is_err());
    }
    let mut changed_request = winner.clone();
    changed_request
        .attributes
        .parameters
        .insert("server".into(), "different".into());
    assert!(matches!(
        engine.update_volume(&changed_request).await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert_eq!(engine.get_volume("workspace").await.unwrap(), Some(winner));
}

#[tokio::test]
async fn corrupt_volume_record_is_not_silently_treated_as_missing() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    engine.create_volume(&record("workspace")).await.unwrap();
    std::fs::write(directory.path().join("volumes/workspace.json"), b"broken").unwrap();
    assert!(matches!(
        engine.get_volume("workspace").await,
        Err(FlameError::Storage(_))
    ));
    assert!(matches!(
        engine.find_volume_metadata(None).await,
        Err(FlameError::Storage(_))
    ));
}

#[tokio::test]
async fn durable_volume_records_support_same_process_lifecycle_and_records_survive_restart() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    assert!(engine.find_volume_metadata(None).await.unwrap().is_empty());
    assert!(engine.get_volume("workspace").await.unwrap().is_none());
    let mut request = record("workspace");
    request.attributes.name = "WORKSPACE".into();
    let original = engine.create_volume(&request).await.unwrap();
    assert_eq!(original.name(), "workspace");
    assert_eq!(
        engine.get_volume("WORKSPACE").await.unwrap(),
        Some(original.clone())
    );
    let mut changing = original.clone();
    changing.state = VolumeState::Deleting;
    let updated = engine.update_volume(&changing).await.unwrap();
    assert_eq!(updated.id, original.id);
    assert_eq!(engine.update_volume(&original).await.unwrap(), updated);
    assert_eq!(
        engine.find_volume_metadata(None).await.unwrap().items,
        vec![updated.clone()]
    );
    engine.delete_volume(&updated.id).await.unwrap();
    engine.delete_volume(&updated.id).await.unwrap();
    assert!(engine.get_volume("workspace").await.unwrap().is_none());
    let replacement = engine.create_volume(&record("workspace")).await.unwrap();
    assert_ne!(replacement.id, original.id);
    assert!(matches!(
        engine.update_volume(&original).await,
        Err(FlameError::VersionMismatch(_))
    ));
    engine.delete_volume(&original.id).await.unwrap();
    engine.delete_volume("workspace").await.unwrap();
    let restarted = connect(&url).await.unwrap();
    assert_eq!(restarted.find_volume_metadata(None).await.unwrap().len(), 1);
    assert_eq!(
        restarted.get_volume("workspace").await.unwrap(),
        Some(replacement.clone())
    );
    assert_eq!(
        engine.get_volume("workspace").await.unwrap(),
        Some(replacement)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn durable_volume_creation_updates_and_deletes_are_atomic() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    let mut creates = Vec::new();
    for _ in 0..16 {
        let engine = engine.clone();
        creates.push(tokio::spawn(async move {
            engine.create_volume(&record("workspace")).await
        }));
    }
    let mut created = Vec::new();
    for create in creates {
        match create.await.unwrap() {
            Ok(volume) => created.push(volume),
            Err(error) => assert!(matches!(error, FlameError::AlreadyExist(_))),
        }
    }
    assert_eq!(created.len(), 1);
    let original = created.pop().unwrap();
    let mut updates = Vec::new();
    for index in 0..16 {
        let engine = engine.clone();
        let mut volume = original.clone();
        volume.state = if index == 0 {
            VolumeState::Deleting
        } else {
            VolumeState::Failed
        };
        updates.push(tokio::spawn(
            async move { engine.update_volume(&volume).await },
        ));
    }
    for update in updates {
        let updated = update.await.unwrap().unwrap();
        assert_eq!(updated.id, original.id);
    }
    let current = engine.get_volume(original.name()).await.unwrap().unwrap();
    assert_eq!(current.state, VolumeState::Deleting);
    let mut deletes = Vec::new();
    for _ in 0..16 {
        let engine = engine.clone();
        let volume = current.clone();
        deletes.push(tokio::spawn(async move {
            engine.delete_volume(&volume.id).await
        }));
    }
    for delete in deletes {
        delete.await.unwrap().unwrap();
    }
    assert!(engine.find_volume_metadata(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn durable_volumes_validate_names_identity_and_backend_immutability() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    for invalid in ["", "../workspace", "/workspace", "a/b", ".hidden", "a\\b"] {
        assert!(matches!(
            engine.create_volume(&record(invalid)).await,
            Err(FlameError::InvalidConfig(_))
        ));
        assert!(matches!(
            engine.get_volume(invalid).await,
            Err(FlameError::InvalidConfig(_))
        ));
    }
    let mut invalid = record("workspace");
    invalid.id.clear();
    assert!(engine.create_volume(&invalid).await.is_err());
    invalid = record("workspace");
    invalid.state = VolumeState::Ready;
    assert!(engine.create_volume(&invalid).await.is_err());
    let original = engine.create_volume(&record("workspace")).await.unwrap();
    let mut duplicate = original.clone();
    duplicate.attributes.name = "other".into();
    assert!(matches!(
        engine.create_volume(&duplicate).await,
        Err(FlameError::AlreadyExist(_))
    ));
    let mut resolved = original.clone();
    resolved.state = VolumeState::Ready;
    resolved.driver_name = Some("nfs.csi.k8s.io".into());
    resolved.volume_handle = Some("opaque".into());
    resolved.volume_context = [("share".into(), "/workspace".into())].into();
    resolved.capacity_bytes = Some(2048);
    resolved.events.push(crate::apis::Event {
        code: 1,
        message: None,
        creation_time: chrono::Utc::now(),
    });
    let saved = engine.update_volume(&resolved).await.unwrap();
    assert!(saved.events.is_empty());
    let metadata = engine.find_volume_metadata(None).await.unwrap();
    assert_eq!(metadata.len(), 1);
    assert!(metadata[0].events.is_empty());
    let mut mutations = Vec::new();
    let mut changed = saved.clone();
    changed.attributes.read_only = true;
    mutations.push(changed);
    let mut changed = saved.clone();
    changed.driver_name = None;
    changed.state = VolumeState::Failed;
    mutations.push(changed);
    let mut changed = saved.clone();
    changed.volume_handle = Some("replacement".into());
    mutations.push(changed);
    let mut changed = saved.clone();
    changed.volume_context.clear();
    mutations.push(changed);
    let mut changed = saved.clone();
    changed.capacity_bytes = Some(4096);
    mutations.push(changed);
    for changed in mutations {
        assert!(matches!(
            engine.update_volume(&changed).await,
            Err(FlameError::InvalidConfig(_))
        ));
    }
    assert_eq!(engine.get_volume("workspace").await.unwrap(), Some(saved));
    let mut missing = record("missing");
    assert!(matches!(
        engine.update_volume(&missing).await,
        Err(FlameError::NotFound(_))
    ));
    missing.attributes.capacity_bytes = Some(0);
    assert!(matches!(
        engine.create_volume(&missing).await,
        Err(FlameError::InvalidConfig(_))
    ));
}

#[tokio::test]
async fn session_mount_maps_persist_and_legacy_metadata_defaults_empty() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    engine
        .register_application("app".into(), ApplicationAttributes::default())
        .await
        .unwrap();
    let mounts = [(
        "workspace".into(),
        VolumeMount {
            source: None,
            mount_path: "/workspace".into(),
            read_only: true,
        },
    )]
    .into();
    let session = engine
        .create_session(SessionAttributes {
            id: "session".into(),
            application: "app".into(),
            volumes: mounts,
            ..Default::default()
        })
        .await
        .unwrap();
    let restarted = connect(&url).await.unwrap();
    assert_eq!(
        restarted
            .get_session("session".into())
            .await
            .unwrap()
            .volumes,
        session.volumes
    );
    assert_eq!(
        restarted.find_session_metadata().await.unwrap()[0].volumes,
        session.volumes
    );
    restarted.close_session("session".into()).await.unwrap();
    assert_eq!(
        connect(&url)
            .await
            .unwrap()
            .get_session("session".into())
            .await
            .unwrap()
            .volumes,
        session.volumes
    );

    let path = directory.path().join("sessions/session/metadata");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    metadata.as_object_mut().unwrap().remove("volumes");
    std::fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(connect(&url)
        .await
        .unwrap()
        .get_session("session".into())
        .await
        .unwrap()
        .volumes
        .is_empty());
}

#[tokio::test]
async fn executor_cleanup_identity_survives_unbind_and_restart_with_legacy_default() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    engine
        .create_node(&Node {
            name: "worker".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let volumes = HashMap::from([(
        "workspace".into(),
        VolumeMount {
            source: None,
            mount_path: "/workspace".into(),
            read_only: false,
        },
    )]);
    let executor = Executor {
        id: "executor".into(),
        node: "worker".into(),
        ssn_id: Some("session".into()),
        volumes: volumes.clone(),
        ..Default::default()
    };
    engine.create_executor(&executor).await.unwrap();
    let mut unbound = executor;
    unbound.ssn_id = None;
    unbound.state = ExecutorState::Unbinding;
    engine.update_executor(&unbound).await.unwrap();
    let restarted = connect(&url).await.unwrap();
    let loaded = restarted
        .get_executor(&"executor".into())
        .await
        .unwrap()
        .unwrap();
    assert!(loaded.ssn_id.is_none());
    assert_eq!(loaded.volumes, volumes);

    let path = directory
        .path()
        .join("nodes/worker/executors/executor/metadata");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    metadata.as_object_mut().unwrap().remove("volumes");
    std::fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(connect(&url)
        .await
        .unwrap()
        .get_executor(&"executor".into())
        .await
        .unwrap()
        .unwrap()
        .volumes
        .is_empty());
}

#[tokio::test]
async fn volume_ready_state_requires_backend_identity() {
    let directory = tempfile::tempdir().unwrap();
    let engine = connect(&format!("fs://{}", directory.path().display()))
        .await
        .unwrap();
    let mut candidate = record("workspace");
    candidate.state = VolumeState::Ready;
    assert!(matches!(
        engine.create_volume(&candidate).await,
        Err(FlameError::InvalidConfig(_))
    ));
    candidate.volume_handle = Some("opaque".into());
    assert!(engine.create_volume(&candidate).await.is_err());
    candidate.driver_name = Some("nfs.csi.k8s.io".into());
    assert!(engine.create_volume(&candidate).await.is_ok());
}

#[tokio::test]
async fn volume_name_boundary_leaves_room_for_metadata_filename() {
    let directory = tempfile::tempdir().unwrap();
    let engine = connect(&format!("fs://{}", directory.path().display()))
        .await
        .unwrap();
    let longest = "v".repeat(250);
    let created = engine.create_volume(&record(&longest)).await.unwrap();
    assert_eq!(engine.get_volume(&longest).await.unwrap(), Some(created));
    for length in [251, 253] {
        let invalid = "v".repeat(length);
        assert!(matches!(
            engine.create_volume(&record(&invalid)).await,
            Err(FlameError::InvalidConfig(_))
        ));
        assert!(matches!(
            engine.get_volume(&invalid).await,
            Err(FlameError::InvalidConfig(_))
        ));
    }
}

#[tokio::test]
async fn resolved_volume_survives_restart_and_rejects_backend_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    let requested = engine.create_volume(&record("workspace")).await.unwrap();
    let id = requested.id().to_owned();
    let mut provisioned = requested.clone();
    provisioned.state = VolumeState::Ready;
    provisioned.driver_name = Some("nfs.csi.k8s.io".into());
    provisioned.volume_handle = Some("opaque-handle".into());
    provisioned.volume_context = [("share".into(), "/workspace".into())].into();
    provisioned.capacity_bytes = Some(2048);
    let saved = engine.update_volume(&provisioned).await.unwrap();
    let restarted = connect(&url).await.unwrap();
    let loaded = restarted.get_volume("workspace").await.unwrap().unwrap();
    assert_eq!(loaded, saved);
    assert_eq!(loaded.id(), id);
    assert_eq!(loaded.attributes, requested.attributes);
    assert_eq!(loaded.attributes.capacity_bytes, Some(1024));
    assert_eq!(loaded.capacity_bytes, Some(2048));

    let mut mutations = Vec::new();
    let mut changed = loaded.clone();
    changed.volume_handle = Some("replacement".into());
    mutations.push(changed);
    let mut changed = loaded.clone();
    changed
        .volume_context
        .insert("share".into(), "/other".into());
    mutations.push(changed);
    let mut changed = loaded.clone();
    changed.capacity_bytes = Some(4096);
    mutations.push(changed);
    let mut changed = loaded.clone();
    changed.driver_name = Some("other.driver".into());
    mutations.push(changed);
    for changed in mutations {
        assert!(matches!(
            restarted.update_volume(&changed).await,
            Err(FlameError::InvalidConfig(_))
        ));
    }
    assert_eq!(
        restarted.get_volume("workspace").await.unwrap(),
        Some(saved)
    );
}

#[tokio::test]
async fn volume_metadata_does_not_persist_or_load_event_history() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    let mut volume = engine.create_volume(&record("workspace")).await.unwrap();
    volume.events.push(crate::apis::Event {
        code: 1,
        message: Some("metadata must not write events".into()),
        creation_time: chrono::Utc::now(),
    });
    let updated = engine.update_volume(&volume).await.unwrap();
    assert!(updated.events.is_empty());
    let path = directory.path().join("volumes/workspace.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(metadata.get("events").is_none());
    assert!(metadata.get("revision").is_none());
    // Legacy revisions are ignored without changing the resource identity.
    metadata
        .as_object_mut()
        .unwrap()
        .insert("revision".into(), serde_json::json!(42));
    // Legacy embedded history must not become an alternate event source.
    metadata.as_object_mut().unwrap().insert(
        "events".into(),
        serde_json::json!([{
            "code": 1, "message": "legacy history", "creation_time": "2026-12-02T00:00:00Z"
        }]),
    );
    std::fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    let restarted = connect(&url).await.unwrap();
    let recovered = restarted.get_volume("workspace").await.unwrap().unwrap();
    assert_eq!(recovered.id, updated.id);
    assert_eq!(recovered, updated);
    assert!(recovered.events.is_empty());
    let metadata = restarted.find_volume_metadata(None).await.unwrap();
    assert_eq!(metadata.len(), 1);
    assert!(metadata[0].events.is_empty());
}
