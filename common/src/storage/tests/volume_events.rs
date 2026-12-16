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
use crate::apis::{Volume, VolumeAttributes};

async fn storage_at(path: &std::path::Path, events: EventManagerPtr) -> Storage {
    let context = FlameClusterContext {
        cluster: crate::ctx::FlameCluster {
            storage: crate::storage::tests::filesystem_url(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut storage = (*new_ptr(&context).await.unwrap()).clone();
    let url = format!("fs://{}", path.display());
    storage.engine = engine::connect(&url).await.unwrap();
    storage.context.cluster.storage = url;
    storage.event_manager = Some(events);
    storage
}

fn requested(name: &str) -> Volume {
    Volume::new(VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    })
}

fn event(message: &str) -> Event {
    Event {
        code: 1,
        message: Some(message.into()),
        creation_time: chrono::DateTime::from_timestamp_millis(Utc::now().timestamp_millis())
            .unwrap(),
    }
}

#[tokio::test]
async fn volume_events_use_event_api_and_metadata_updates_cannot_replace_history() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let events: EventManagerPtr = if file_backed {
            Arc::new(
                FsEventManager::new(directory.path().join("events").to_str().unwrap()).unwrap(),
            )
        } else {
            Arc::new(MemoryEventManager::new())
        };
        let metadata = directory.path().join("metadata");
        let storage = storage_at(&metadata, events.clone()).await;
        let mut volume = storage
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        let scope = EventScope::from(&volume);
        let recorded = event("controller unavailable");
        storage
            .record_event(scope.clone(), recorded.clone())
            .await
            .unwrap();
        let subject_event = event("subentity event");
        storage
            .record_event(scope.clone().with_subject(7), subject_event.clone())
            .await
            .unwrap();
        let expected = vec![recorded.clone(), subject_event.clone()];
        volume.events = vec![event("caller supplied history")];
        let updated = storage.update_volume(&volume).await.unwrap();
        assert_eq!(updated.events, expected);
        assert_eq!(
            storage
                .get_volume("workspace")
                .await
                .unwrap()
                .unwrap()
                .events,
            expected
        );
        assert_eq!(
            storage.find_volumes(None).await.unwrap()[0].events,
            expected
        );
        let filter = crate::apis::VolumeFilter {
            names: Some(vec!["WORKSPACE".into()]),
            paging: Some(crate::apis::Paging::new().with_limit(1).unwrap()),
        };
        let page = storage.find_volumes(Some(&filter)).await.unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page.paging.total(), Some(1));
        assert_eq!(page[0].events, expected);
        let metadata_page = storage.find_volume_metadata(Some(&filter)).await.unwrap();
        assert_eq!(metadata_page.paging, page.paging);
        assert_eq!(metadata_page.len(), page.len());
        assert_eq!(metadata_page[0].id, page[0].id);
        assert!(metadata_page[0].events.is_empty());
        assert_eq!(events.find_events(scope).unwrap(), expected);
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(metadata.join("volumes/workspace.json")).unwrap(),
        )
        .unwrap();
        assert!(
            raw.get("events").is_none(),
            "metadata must not duplicate event storage"
        );
    }
}

#[tokio::test]
async fn volume_event_history_recovers_through_event_api() {
    let directory = tempfile::tempdir().unwrap();
    let metadata = directory.path().join("metadata");
    let events_path = directory.path().join("events");
    let expected = event("provisioning retry failed");
    {
        let events = Arc::new(FsEventManager::new(events_path.to_str().unwrap()).unwrap());
        let storage = storage_at(&metadata, events).await;
        let volume = storage
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        storage
            .record_event(EventScope::volume(volume.id), expected.clone())
            .await
            .unwrap();
    }
    let events = Arc::new(FsEventManager::new(events_path.to_str().unwrap()).unwrap());
    let restarted = storage_at(&metadata, events).await;
    restarted.load_data().await.unwrap();
    assert_eq!(
        restarted
            .get_volume("workspace")
            .await
            .unwrap()
            .unwrap()
            .events,
        vec![expected]
    );
}

#[tokio::test]
async fn volume_deletion_and_name_reuse_do_not_inherit_events_or_remove_session_events() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let events: EventManagerPtr = if file_backed {
            Arc::new(
                FsEventManager::new(directory.path().join("events").to_str().unwrap()).unwrap(),
            )
        } else {
            Arc::new(MemoryEventManager::new())
        };
        let storage = storage_at(&directory.path().join("metadata"), events.clone()).await;
        let volume = storage
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        let scope = EventScope::from(&volume);
        let session_id = volume.id.clone();
        storage
            .create_session(SessionAttributes {
                id: session_id.clone(),
                application: "test-app".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        storage
            .record_event(
                EventScope::session(session_id.clone()),
                event("session event"),
            )
            .await
            .unwrap();
        storage
            .record_event(scope.clone(), event("volume event"))
            .await
            .unwrap();
        storage.delete_volume(&volume.id).await.unwrap();
        storage
            .record_event(scope.clone(), event("late volume event"))
            .await
            .unwrap();
        assert!(events.find_events(scope).unwrap().is_empty());
        let replacement = storage
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        assert_ne!(replacement.id, volume.id);
        assert!(replacement.events.is_empty());
        assert_eq!(
            storage.get_session(session_id).await.unwrap().events[0]
                .message
                .as_deref(),
            Some("session event")
        );
    }
}

#[tokio::test]
async fn delayed_volume_event_setup_does_not_resurrect_deleted_scope() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let events: EventManagerPtr = if file_backed {
            Arc::new(
                FsEventManager::new(directory.path().join("events").to_str().unwrap()).unwrap(),
            )
        } else {
            Arc::new(MemoryEventManager::new())
        };
        let storage = storage_at(&directory.path().join("metadata"), events.clone()).await;
        let volume = storage
            .engine
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        storage.engine.delete_volume(&volume.id).await.unwrap();
        // Resume the event setup half of creation after metadata was deleted.
        storage.setup_volume_events(&volume).await;
        let scope = EventScope::volume(volume.id);
        assert!(events.record_event(scope.clone(), event("late")).is_err());
        assert!(events.find_events(scope).unwrap().is_empty());
    }
}

#[tokio::test]
async fn deleted_uuid_and_unknown_uuid_preserve_replacement_event_history() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let events: EventManagerPtr = if file_backed {
            Arc::new(
                FsEventManager::new(directory.path().join("events").to_str().unwrap()).unwrap(),
            )
        } else {
            Arc::new(MemoryEventManager::new())
        };
        let storage = storage_at(&directory.path().join("metadata"), events.clone()).await;
        let original = storage
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        storage.delete_volume(&original.id).await.unwrap();
        let replacement = storage
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        assert_ne!(replacement.id, original.id);
        let scope = EventScope::from(&replacement);
        let expected = event("retry pending");
        storage
            .record_event(scope.clone(), expected.clone())
            .await
            .unwrap();
        for id in [original.id.clone(), uuid::Uuid::new_v4().to_string()] {
            storage.delete_volume(&id).await.unwrap();
            assert_eq!(
                storage.get_volume("workspace").await.unwrap().unwrap().id,
                replacement.id
            );
            assert_eq!(
                events.find_events(scope.clone()).unwrap(),
                vec![expected.clone()]
            );
            assert_eq!(
                storage
                    .get_volume("workspace")
                    .await
                    .unwrap()
                    .unwrap()
                    .events,
                vec![expected.clone()]
            );
        }
    }
}

#[tokio::test]
async fn post_commit_volume_delete_error_retires_event_scope() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let events: EventManagerPtr = if file_backed {
            Arc::new(
                FsEventManager::new(directory.path().join("events").to_str().unwrap()).unwrap(),
            )
        } else {
            Arc::new(MemoryEventManager::new())
        };
        let mut storage = storage_at(&directory.path().join("metadata"), events.clone()).await;
        let volume = storage
            .create_volume(&requested("workspace"))
            .await
            .unwrap();
        let scope = EventScope::from(&volume);
        storage
            .record_event(scope.clone(), event("before deletion"))
            .await
            .unwrap();
        storage.engine = super::concurrency::fail_after_volume_delete(storage.engine.clone());
        let error = storage.delete_volume(&volume.id).await.unwrap_err();
        assert!(
            matches!(error, FlameError::Storage(message) if message == "injected post-commit volume delete failure")
        );
        assert!(storage.get_volume(volume.name()).await.unwrap().is_none());
        assert!(events.find_events(scope.clone()).unwrap().is_empty());
        storage
            .record_event(scope.clone(), event("late"))
            .await
            .unwrap();
        assert!(events.find_events(scope).unwrap().is_empty());
    }
}

#[tokio::test]
async fn missing_uuid_delete_does_not_retire_unrelated_live_scopes() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let events: EventManagerPtr = if file_backed {
            Arc::new(
                FsEventManager::new(directory.path().join("events").to_str().unwrap()).unwrap(),
            )
        } else {
            Arc::new(MemoryEventManager::new())
        };
        let mut storage = storage_at(&directory.path().join("metadata"), events.clone()).await;
        let target = storage.create_volume(&requested("target")).await.unwrap();
        let other = storage.create_volume(&requested("other")).await.unwrap();
        let expected = event("live scope");
        for volume in [&target, &other] {
            storage
                .record_event(EventScope::from(volume), expected.clone())
                .await
                .unwrap();
        }
        storage.engine = super::concurrency::fail_after_volume_delete(storage.engine.clone());
        // The injected wrapper reports a post-commit error even for an
        // idempotent missing-UUID delete. No live scope belongs to that UUID.
        assert!(matches!(
            storage.delete_volume(&uuid::Uuid::new_v4().to_string()).await,
            Err(FlameError::Storage(message)) if message == "injected post-commit volume delete failure"
        ));
        for volume in [&target, &other] {
            assert!(storage.get_volume(volume.name()).await.unwrap().is_some());
            assert_eq!(
                events.find_events(EventScope::from(volume)).unwrap(),
                vec![expected.clone()]
            );
        }
    }
}

#[tokio::test]
async fn none_missing_volume_delete_preserves_live_events() {
    let directory = tempfile::tempdir().unwrap();
    let events: EventManagerPtr = Arc::new(MemoryEventManager::new());
    let mut storage = storage_at(&directory.path().join("metadata"), events.clone()).await;
    storage.engine = engine::connect(&crate::storage::tests::filesystem_url())
        .await
        .unwrap();
    storage.context.cluster.storage = crate::storage::tests::filesystem_url();
    let live = storage.create_volume(&requested("live")).await.unwrap();
    let expected = event("live scope");
    storage
        .record_event(EventScope::from(&live), expected.clone())
        .await
        .unwrap();
    storage
        .delete_volume(&uuid::Uuid::new_v4().to_string())
        .await
        .unwrap();
    assert_eq!(
        storage.get_volume("live").await.unwrap().unwrap().events,
        vec![expected.clone()]
    );
    assert_eq!(
        events.find_events(EventScope::from(&live)).unwrap(),
        vec![expected]
    );
    assert_eq!(storage.find_volumes(None).await.unwrap().len(), 1);
    storage.delete_volume(&live.id).await.unwrap();
    assert!(events
        .find_events(EventScope::from(&live))
        .unwrap()
        .is_empty());
}
