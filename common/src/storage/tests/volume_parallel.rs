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

use super::concurrency::{
    inject_volume_faults, volume_request, volume_storage, Gate, VolumeFaults,
};
use crate::apis::VolumeState;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_volume_update_does_not_block_another_volume() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let first = storage.create_volume(&volume_request()).await.unwrap();
    let first_name = first.name().to_string();
    let mut other = volume_request();
    other.attributes.name = "other".into();
    let other = storage.create_volume(&other).await.unwrap();
    let gate = Arc::new(Gate::default());
    inject_volume_faults(
        &mut storage,
        Arc::new(VolumeFaults {
            update_gate: Some(gate.clone()),
            update_gate_volume_id: Some(first.id.clone()),
            ..Default::default()
        }),
    );
    let storage = Arc::new(storage);
    let slow = {
        let storage = storage.clone();
        tokio::spawn(async move {
            storage
                .update_volume_state(&first, VolumeState::Failed)
                .await
        })
    };
    gate.started.notified().await;
    let mut reading = Box::pin(storage.get_volume(&first_name));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(reading.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let mut listing = Box::pin(storage.list_volumes(None));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(listing.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let mut snapshot = Box::pin(storage.snapshot());
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(snapshot.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let filter = crate::apis::VolumeFilter {
        names: Some(vec!["OTHER".into(), "other".into()]),
        paging: None,
    };
    let filtered =
        tokio::time::timeout(Duration::from_secs(1), storage.list_volumes(Some(&filter)))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, other.id);
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        storage.update_volume_state(&other, VolumeState::Failed),
    )
    .await;
    gate.release.notify_one();
    slow.await.unwrap().unwrap();
    assert_eq!(reading.await.unwrap().unwrap().state, VolumeState::Failed);
    assert_eq!(listing.await.unwrap().len(), 2);
    assert_eq!(
        snapshot
            .await
            .unwrap()
            .volumes
            .into_iter()
            .find(|volume| volume.name() == first_name)
            .unwrap()
            .state,
        VolumeState::Failed
    );
    assert_eq!(result.unwrap().unwrap().state, VolumeState::Failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_volume_delete_does_not_block_another_volume_update() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let first = storage.create_volume(&volume_request()).await.unwrap();
    let first_name = first.name().to_string();
    let mut other = volume_request();
    other.attributes.name = "other".into();
    let other = storage.create_volume(&other).await.unwrap();
    let gate = Arc::new(Gate::default());
    inject_volume_faults(
        &mut storage,
        Arc::new(VolumeFaults {
            delete_gate: Some(gate.clone()),
            ..Default::default()
        }),
    );
    let storage = Arc::new(storage);
    let slow = {
        let storage = storage.clone();
        tokio::spawn(async move { storage.delete_volume(&first.id).await })
    };
    gate.started.notified().await;
    let mut reading = Box::pin(storage.get_volume(&first_name));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(reading.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        storage.update_volume_state(&other, VolumeState::Failed),
    )
    .await;
    gate.release.notify_one();
    slow.await.unwrap().unwrap();
    assert!(reading.await.unwrap().is_none());
    assert_eq!(result.unwrap().unwrap().state, VolumeState::Failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_name_creation_can_retry_after_deletion() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let first = storage.create_volume(&volume_request()).await.unwrap();
    let next = volume_request();
    let gate = Arc::new(Gate::default());
    inject_volume_faults(
        &mut storage,
        Arc::new(VolumeFaults {
            delete_gate: Some(gate.clone()),
            ..Default::default()
        }),
    );
    let storage = Arc::new(storage);
    let deleting = {
        let storage = storage.clone();
        tokio::spawn(async move { storage.delete_volume(&first.id).await })
    };
    gate.started.notified().await;
    let mut creating = Box::pin(storage.create_volume(&next));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(creating.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    gate.release.notify_one();
    deleting.await.unwrap().unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), creating).await,
        Ok(Err(crate::FlameError::NotFound(_)))
    ));
    let created = storage.create_volume(&next).await.unwrap();
    assert_eq!(created.id, next.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_duplicate_volume_deletion_is_idempotent() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let volume = storage.create_volume(&volume_request()).await.unwrap();
    let gate = Arc::new(Gate::default());
    inject_volume_faults(
        &mut storage,
        Arc::new(VolumeFaults {
            delete_gate: Some(gate.clone()),
            ..Default::default()
        }),
    );
    let storage = Arc::new(storage);
    let first = {
        let storage = storage.clone();
        let id = volume.id.clone();
        tokio::spawn(async move { storage.delete_volume(&id).await })
    };
    gate.started.notified().await;
    let mut second = Box::pin(storage.delete_volume(&volume.id));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(second.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    gate.release.notify_one();
    first.await.unwrap().unwrap();
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(second.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    gate.started.notified().await;
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), second)
        .await
        .unwrap()
        .unwrap();
}
