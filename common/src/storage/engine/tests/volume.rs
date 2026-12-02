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
use crate::apis::{Volume, VolumeAttributes, VolumeMount, VolumeState};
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

#[tokio::test]
async fn volume_records_survive_restart_and_reject_stale_updates_and_deletes() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let first = connect(&url).await.unwrap();
    let original = first.create_volume(&record("workspace")).await.unwrap();
    let mut changing = original.clone();
    changing.state = VolumeState::Deleting;
    let updated = first.update_volume(&changing).await.unwrap();
    assert_eq!(updated.revision, 2);
    assert!(matches!(
        first.update_volume(&changing).await,
        Err(FlameError::VersionMismatch(_))
    ));
    assert!(matches!(
        first
            .delete_volume(original.name(), &original.id, original.revision)
            .await,
        Err(FlameError::VersionMismatch(_))
    ));
    let restarted = connect(&url).await.unwrap();
    assert_eq!(
        restarted.get_volume("workspace").await.unwrap(),
        Some(updated.clone())
    );
    assert_eq!(
        restarted.find_volumes().await.unwrap().as_slice(),
        std::slice::from_ref(&updated)
    );
    restarted
        .delete_volume(updated.name(), &updated.id, updated.revision)
        .await
        .unwrap();
    let replacement = restarted.create_volume(&record("workspace")).await.unwrap();
    assert_ne!(replacement.id, original.id);
    assert!(matches!(
        restarted
            .delete_volume(original.name(), &original.id, replacement.revision)
            .await,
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
        engine.find_volumes().await,
        Err(FlameError::Storage(_))
    ));
}

#[tokio::test]
async fn nondurable_engine_rejects_every_volume_record_operation() {
    let engine = connect("none").await.unwrap();
    let record = record("workspace");
    assert!(matches!(
        engine.create_volume(&record).await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert!(matches!(
        engine.get_volume("workspace").await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert!(matches!(
        engine.find_volumes().await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert!(matches!(
        engine.update_volume(&record).await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert!(matches!(
        engine.delete_volume(record.name(), &record.id, 1).await,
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
    // Legacy embedded history must not become an alternate event source.
    metadata.as_object_mut().unwrap().insert(
        "events".into(),
        serde_json::json!([{
            "code": 1, "message": "legacy history", "creation_time": "2026-12-02T00:00:00Z"
        }]),
    );
    std::fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(connect(&url)
        .await
        .unwrap()
        .get_volume("workspace")
        .await
        .unwrap()
        .unwrap()
        .events
        .is_empty());
}
