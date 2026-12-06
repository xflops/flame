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
use crate::controller::gc::{GarbageCollectableStorage, GarbageCollector};
use crate::metadata::Metadata;
use crate::model::{ObjectFilter, ObjectMetadata};
use async_trait::async_trait;
use common::apis::{VolumeAttributes, VolumeState};
use common::volumes::Node;
use rpc::flame::v1 as flame_rpc;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Mutex as StdMutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;

fn collector(metadata: Arc<dyn Metadata>) -> GarbageCollector {
    struct EmptyStorage;
    #[async_trait]
    impl GarbageCollectableStorage for EmptyStorage {
        async fn list(&self, _: &ObjectFilter) -> Result<Vec<ObjectMetadata>, FlameError> {
            Ok(Vec::new())
        }
        async fn delete(&self, _: &ObjectMetadata) -> Result<bool, FlameError> {
            Ok(false)
        }
    }
    GarbageCollector::with_dependencies(Arc::new(EmptyStorage), metadata)
}

struct Lookup(RwLock<Result<Option<Volume>, Status>>);
#[async_trait]
impl Metadata for Lookup {
    async fn list_volumes(
        &self,
        request: flame_rpc::ListVolumesRequest,
    ) -> Result<flame_rpc::VolumeList, Status> {
        let volumes = self
            .0
            .read()
            .unwrap()
            .clone()?
            .into_iter()
            .filter(|volume| request.names.contains(&volume.attributes.name))
            .map(|volume| (&volume).into())
            .collect::<Vec<_>>();
        let mut paging = request.paging.unwrap();
        paging.total = Some(volumes.len() as u64);
        Ok(flame_rpc::VolumeList {
            volumes,
            paging: Some(paging),
        })
    }
    async fn get_volume(&self, _: &str) -> Result<Volume, Status> {
        self.0
            .read()
            .unwrap()
            .clone()?
            .ok_or_else(|| Status::not_found("volume"))
    }
    async fn list_applications(
        &self,
        _: flame_rpc::ListApplicationsRequest,
    ) -> Result<flame_rpc::ApplicationList, Status> {
        Err(Status::unimplemented(
            "volume tests do not query applications",
        ))
    }

    async fn list_sessions(
        &self,
        _: flame_rpc::ListSessionsRequest,
    ) -> Result<flame_rpc::SessionList, Status> {
        Err(Status::unimplemented("volume tests do not query sessions"))
    }
}

#[derive(Default)]
struct FakeNode {
    publications: StdMutex<Vec<(String, PathBuf, bool)>>,
    unpublications: StdMutex<Vec<(String, PathBuf)>>,
    fail_cleanup: std::sync::atomic::AtomicBool,
    busy_cleanup: std::sync::atomic::AtomicBool,
    fail_publish: std::sync::atomic::AtomicBool,
    mounted: std::sync::atomic::AtomicBool,
    blocked: std::sync::atomic::AtomicBool,
    entered: Notify,
    resume: Notify,
}
#[async_trait]
impl Node for FakeNode {
    async fn publish(
        &self,
        volume: &Volume,
        target: &Path,
        read_only: bool,
    ) -> Result<(), FlameError> {
        self.publications
            .lock()
            .unwrap()
            .push((volume.id.clone(), target.into(), read_only));
        if self.blocked.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        fs::create_dir_all(target).unwrap();
        self.mounted.store(true, Ordering::SeqCst);
        if self.fail_publish.load(Ordering::SeqCst) {
            return Err(FlameError::Network("publish reply lost".into()));
        }
        Ok(())
    }
    async fn unpublish(&self, volume: &Volume, target: &Path) -> Result<(), FlameError> {
        self.unpublications
            .lock()
            .unwrap()
            .push((volume.id.clone(), target.into()));
        if self.busy_cleanup.load(Ordering::SeqCst) {
            return Err(FlameError::Network("mount is busy".into()));
        }
        // Model an unmount that committed before its response was lost.
        self.mounted.store(false, Ordering::SeqCst);
        if self.fail_cleanup.load(Ordering::SeqCst) {
            return Err(FlameError::Network("driver unavailable".into()));
        }
        Ok(())
    }
}

fn volume() -> Volume {
    let mut volume = Volume::new(VolumeAttributes {
        name: "workspace".into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    });
    volume.state = VolumeState::Ready;
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some("backend-handle".into());
    volume
}

async fn manager(
    root: &Path,
    node: Arc<FakeNode>,
    metadata: Arc<dyn Metadata>,
) -> Arc<VolumeCache> {
    let mut cache = VolumeCache::prepare(
        root,
        [("nfs".into(), "tcp://127.0.0.1:1".into())].into(),
        metadata,
    )
    .await
    .unwrap();
    cache.publisher = Some(
        cache
            .publisher
            .take()
            .unwrap()
            .with_node("tcp://127.0.0.1:1", node)
            .unwrap(),
    );
    cache
        .publisher
        .as_ref()
        .unwrap()
        .cleanup(|_| async { Ok(()) })
        .await
        .unwrap();
    Arc::new(cache)
}

#[tokio::test]
async fn deletion_gc_unmounts_while_acquired_publications_are_held() {
    let root = tempfile::tempdir().unwrap();
    let current = volume();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(current.clone())))));
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    let publication = cache
        .acquire(lookup.get_volume("WORKSPACE").await.unwrap())
        .await
        .unwrap();
    let mut deleting = current;
    deleting.state = VolumeState::Deleting;
    *lookup.0.write().unwrap() = Ok(Some(deleting));
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.publications.lock().unwrap().len(), 1);
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert!(!publication.source().unwrap().exists());
    assert!(cache.publications().await.is_empty());
    assert_eq!(
        fs::read_dir(root.path().join("journals")).unwrap().count(),
        0
    );
    *lookup.0.write().unwrap() = Ok(Some(volume()));
    let _next = cache
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .unwrap();
    assert_eq!(node.publications.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn resolved_volume_preserves_readonly_mode_and_gc_retires_missing_metadata() {
    let root = tempfile::tempdir().unwrap();
    let mut volume = volume();
    volume.attributes.read_only = true;
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(volume)))));
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    let publication = cache
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .unwrap();
    assert!(publication.mount.read_only);
    assert!(node.publications.lock().unwrap()[0].2);
    *lookup.0.write().unwrap() = Ok(None);
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert!(!publication.source().unwrap().exists());
}

#[tokio::test]
async fn same_name_replacement_never_reuses_a_previous_backend_mount() {
    let root = tempfile::tempdir().unwrap();
    let first = volume();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(first.clone())))));
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    let first_publication = cache
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .unwrap();
    let mut replacement = volume();
    replacement.volume_handle = Some("replacement-backend".into());
    *lookup.0.write().unwrap() = Ok(Some(replacement.clone()));
    let second_publication = cache
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .unwrap();
    assert_ne!(
        first_publication.source().unwrap(),
        second_publication.source().unwrap()
    );
    assert_eq!(node.publications.lock().unwrap().len(), 2);
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert_eq!(node.unpublications.lock().unwrap()[0].0, first.id);
    assert!(!first_publication.source().unwrap().exists());
    assert!(second_publication.source().unwrap().exists());
    assert_eq!(cache.publications().await.len(), 1);
    *lookup.0.write().unwrap() = Ok(None);
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 2);
    assert!(!second_publication.source().unwrap().exists());
}

#[tokio::test]
async fn busy_unpublish_is_retried_on_the_next_gc_pass_without_waiting_for_io() {
    let root = tempfile::tempdir().unwrap();
    let current = volume();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(current.clone())))));
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    let publication = cache
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .unwrap();
    let journal = root
        .path()
        .join("journals")
        .join(format!("{}.json", current.id));

    *lookup.0.write().unwrap() = Ok(None);
    node.busy_cleanup.store(true, Ordering::SeqCst);
    assert!(collector(lookup.clone()).volume_gc(&cache).await.is_err());
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert!(node.mounted.load(Ordering::SeqCst));
    assert!(journal.is_file());
    assert!(cache.publications().await[&current.id].as_ref().is_none());

    // Pending cleanup retries even if the frontend is unavailable on the next pass.
    *lookup.0.write().unwrap() = Err(Status::unavailable("frontend unavailable"));
    node.busy_cleanup.store(false, Ordering::SeqCst);
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 2);
    assert!(!node.mounted.load(Ordering::SeqCst));
    assert!(!publication.source().unwrap().exists());
    assert!(!journal.exists());
    assert!(cache.publications().await.is_empty());
}

#[tokio::test]
async fn failed_cleanup_retains_journal_and_retries_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let volume = volume();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(volume.clone())))));
    let node = Arc::new(FakeNode::default());
    {
        let manager = manager(root.path(), node.clone(), lookup.clone()).await;
        {
            let _publication = manager
                .acquire(lookup.get_volume("workspace").await.unwrap())
                .await
                .unwrap();
        }
        *lookup.0.write().unwrap() = Ok(None);
        node.fail_cleanup.store(true, Ordering::SeqCst);
        assert!(collector(lookup.clone()).volume_gc(&manager).await.is_err());
        assert!(root
            .path()
            .join("journals")
            .join(format!("{}.json", volume.id))
            .is_file());
    }
    node.fail_cleanup.store(false, Ordering::SeqCst);
    *lookup.0.write().unwrap() = Ok(None);
    // Recovery uses journaled endpoints even after cache.volumes is cleared.
    let mut cache = VolumeCache::prepare(root.path(), HashMap::new(), lookup.clone())
        .await
        .unwrap();
    cache.publisher = Some(
        cache
            .publisher
            .take()
            .unwrap()
            .with_node("tcp://127.0.0.1:1", node.clone())
            .unwrap(),
    );
    cache
        .publisher
        .as_ref()
        .unwrap()
        .cleanup(|_| async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 2);
    assert_eq!(
        fs::read_dir(root.path().join("journals")).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn cancelled_acquire_finishes_publication_before_gc_can_unmount() {
    let root = tempfile::tempdir().unwrap();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(volume())))));
    let node = Arc::new(FakeNode::default());
    node.blocked.store(true, Ordering::SeqCst);
    let manager = manager(root.path(), node.clone(), lookup.clone()).await;
    let acquiring = {
        let manager = manager.clone();
        let lookup = lookup.clone();
        tokio::spawn(async move {
            manager
                .acquire(lookup.get_volume("workspace").await.unwrap())
                .await
        })
    };
    node.entered.notified().await;
    assert_eq!(
        fs::read_dir(root.path().join("journals")).unwrap().count(),
        1
    );
    acquiring.abort();
    let _ = acquiring.await;
    *lookup.0.write().unwrap() = Ok(None);
    let cleaning = {
        let manager = manager.clone();
        let lookup = lookup.clone();
        tokio::spawn(async move { collector(lookup.clone()).volume_gc(&manager).await })
    };
    tokio::task::yield_now().await;
    assert!(node.unpublications.lock().unwrap().is_empty());
    node.resume.notify_one();
    cleaning.await.unwrap().unwrap();
    // Cleanup reconciles the journal after cancelled publication finishes.
    collector(lookup.clone()).volume_gc(&manager).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn failed_unpublish_must_finish_cleanup_and_republish_before_reuse() {
    let root = tempfile::tempdir().unwrap();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(volume())))));
    let node = Arc::new(FakeNode::default());
    let manager = manager(root.path(), node.clone(), lookup.clone()).await;
    {
        let _publication = manager
            .acquire(lookup.get_volume("workspace").await.unwrap())
            .await
            .unwrap();
    }
    let current = lookup
        .0
        .read()
        .unwrap()
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap()
        .clone();
    *lookup.0.write().unwrap() = Ok(None);
    node.fail_cleanup.store(true, Ordering::SeqCst);
    assert!(collector(lookup.clone()).volume_gc(&manager).await.is_err());
    assert!(!node.mounted.load(Ordering::SeqCst));
    *lookup.0.write().unwrap() = Ok(Some(current));
    assert!(manager
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .is_err());
    assert_eq!(node.publications.lock().unwrap().len(), 1);
    node.fail_cleanup.store(false, Ordering::SeqCst);
    let _publication = manager
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .unwrap();
    assert_eq!(node.publications.lock().unwrap().len(), 2);
    assert!(node.mounted.load(Ordering::SeqCst));
    assert_eq!(node.unpublications.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn ready_volume_mounts_survive_idle_gc_and_reuse_the_same_publication() {
    let root = tempfile::tempdir().unwrap();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(volume())))));
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    let source = {
        let operation = cache
            .acquire(lookup.get_volume("workspace").await.unwrap())
            .await
            .unwrap();
        operation.source().unwrap().to_path_buf()
    };
    for _ in 0..2 {
        collector(lookup.clone()).volume_gc(&cache).await.unwrap();
        assert!(node.unpublications.lock().unwrap().is_empty());
        let operation = cache
            .acquire(lookup.get_volume("workspace").await.unwrap())
            .await
            .unwrap();
        assert_eq!(operation.source().unwrap(), source);
    }
    assert_eq!(node.publications.lock().unwrap().len(), 1);
    assert!(node.mounted.load(Ordering::SeqCst));
    assert_eq!(cache.publications().await.len(), 1);
}

#[tokio::test]
async fn metadata_failures_retain_mounts_and_only_deleting_state_retires_the_same_uuid() {
    let root = tempfile::tempdir().unwrap();
    let current = volume();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(current.clone())))));
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    {
        let _publication = cache
            .acquire(lookup.get_volume("workspace").await.unwrap())
            .await
            .unwrap();
    }
    for code in [
        tonic::Code::Unavailable,
        tonic::Code::PermissionDenied,
        tonic::Code::Internal,
    ] {
        *lookup.0.write().unwrap() = Err(Status::new(code, "metadata lookup failed"));
        assert!(collector(lookup.clone()).volume_gc(&cache).await.is_err());
        assert!(node.unpublications.lock().unwrap().is_empty());
        assert!(cache.publications().await[&current.id].is_some());
        assert!(node.mounted.load(Ordering::SeqCst));
    }
    for state in [
        VolumeState::Ready,
        VolumeState::Failed,
        VolumeState::Provisioning,
    ] {
        let mut metadata = current.clone();
        metadata.state = state;
        *lookup.0.write().unwrap() = Ok(Some(metadata));
        collector(lookup.clone()).volume_gc(&cache).await.unwrap();
        assert!(node.unpublications.lock().unwrap().is_empty());
    }
    let mut metadata = current;
    metadata.state = VolumeState::Deleting;
    *lookup.0.write().unwrap() = Ok(Some(metadata));
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert!(cache.publications().await.is_empty());
}

#[tokio::test]
async fn uncertain_publication_is_cleaned_without_requiring_frontend_metadata() {
    let root = tempfile::tempdir().unwrap();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(volume())))));
    let node = Arc::new(FakeNode::default());
    node.fail_publish.store(true, Ordering::SeqCst);
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    assert!(cache
        .acquire(lookup.get_volume("workspace").await.unwrap())
        .await
        .is_err());
    assert!(node.mounted.load(Ordering::SeqCst));
    *lookup.0.write().unwrap() = Err(Status::unavailable("frontend unavailable"));
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert!(!node.mounted.load(Ordering::SeqCst));
    assert!(cache.publications().await.is_empty());
}

struct BlockedLookup {
    inner: Arc<Lookup>,
    block_once: std::sync::atomic::AtomicBool,
    entered: Notify,
    resume: Notify,
}

#[async_trait]
impl Metadata for BlockedLookup {
    async fn get_volume(&self, name: &str) -> Result<Volume, Status> {
        self.inner.get_volume(name).await
    }
    async fn list_volumes(
        &self,
        request: flame_rpc::ListVolumesRequest,
    ) -> Result<flame_rpc::VolumeList, Status> {
        let result = self.inner.list_volumes(request).await;
        if self.block_once.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        result
    }
    async fn list_applications(
        &self,
        _: flame_rpc::ListApplicationsRequest,
    ) -> Result<flame_rpc::ApplicationList, Status> {
        Err(Status::unimplemented(
            "volume tests do not query applications",
        ))
    }

    async fn list_sessions(
        &self,
        _: flame_rpc::ListSessionsRequest,
    ) -> Result<flame_rpc::SessionList, Status> {
        Err(Status::unimplemented("volume tests do not query sessions"))
    }
}

#[tokio::test]
async fn slow_metadata_does_not_lock_acquisition_or_retire_a_republished_mount() {
    let root = tempfile::tempdir().unwrap();
    let current = volume();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(current.clone())))));
    let blocked = Arc::new(BlockedLookup {
        inner: lookup.clone(),
        block_once: std::sync::atomic::AtomicBool::new(false),
        entered: Notify::new(),
        resume: Notify::new(),
    });
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), blocked.clone()).await;
    {
        let _publication = cache
            .acquire(lookup.get_volume("workspace").await.unwrap())
            .await
            .unwrap();
    }
    let previous_entry = cache.publications().await[&current.id].clone();
    *lookup.0.write().unwrap() = Ok(None);
    blocked.block_once.store(true, Ordering::SeqCst);
    let first_gc = {
        let cache = cache.clone();
        let blocked = blocked.clone();
        tokio::spawn(async move { collector(blocked.clone()).volume_gc(&cache).await })
    };
    blocked.entered.notified().await;
    // Another GC may finish while the first metadata lookup is suspended.
    tokio::time::timeout(
        Duration::from_secs(1),
        collector(lookup.clone()).volume_gc(&cache),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    *lookup.0.write().unwrap() = Ok(Some(current.clone()));
    {
        let _publication = tokio::time::timeout(
            Duration::from_secs(1),
            cache.acquire(lookup.get_volume("workspace").await.unwrap()),
        )
        .await
        .unwrap()
        .unwrap();
    }
    assert!(!Arc::ptr_eq(
        &previous_entry,
        &cache.publications().await[&current.id]
    ));
    assert_eq!(node.publications.lock().unwrap().len(), 2);
    blocked.resume.notify_one();
    first_gc.await.unwrap().unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert!(node.mounted.load(Ordering::SeqCst));
    assert_eq!(cache.publications().await.len(), 1);
}

#[tokio::test]
async fn an_acquired_publication_does_not_gate_deletion_gc() {
    let root = tempfile::tempdir().unwrap();
    let current = volume();
    let lookup = Arc::new(Lookup(RwLock::new(Ok(Some(current.clone())))));
    let blocked = Arc::new(BlockedLookup {
        inner: lookup.clone(),
        block_once: std::sync::atomic::AtomicBool::new(false),
        entered: Notify::new(),
        resume: Notify::new(),
    });
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), blocked.clone()).await;
    {
        let _publication = cache
            .acquire(lookup.get_volume("workspace").await.unwrap())
            .await
            .unwrap();
    }
    let mut deleting = current.clone();
    deleting.state = VolumeState::Deleting;
    *lookup.0.write().unwrap() = Ok(Some(deleting.clone()));
    blocked.block_once.store(true, Ordering::SeqCst);
    let cleaning = {
        let cache = cache.clone();
        let blocked = blocked.clone();
        tokio::spawn(async move { collector(blocked.clone()).volume_gc(&cache).await })
    };
    blocked.entered.notified().await;
    // Model a concurrently admitted request with an earlier Ready lookup.
    *lookup.0.write().unwrap() = Ok(Some(current));
    {
        let publication = tokio::time::timeout(
            Duration::from_secs(1),
            cache.acquire(lookup.get_volume("workspace").await.unwrap()),
        )
        .await
        .unwrap()
        .unwrap();
        blocked.resume.notify_one();
        cleaning.await.unwrap().unwrap();
        assert_eq!(node.unpublications.lock().unwrap().len(), 1);
        assert!(!publication.source().unwrap().exists());
    }
    *lookup.0.write().unwrap() = Ok(Some(deleting));
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
}

/// Script list responses while making accidental per-volume metadata requests fail.
struct ListLookup {
    requests: StdMutex<Vec<flame_rpc::ListVolumesRequest>>,
    responses: StdMutex<std::collections::VecDeque<Result<flame_rpc::VolumeList, Status>>>,
}

#[async_trait]
impl Metadata for ListLookup {
    async fn get_volume(&self, _: &str) -> Result<Volume, Status> {
        panic!("volume GC must use filtered ListVolumes requests")
    }
    async fn list_volumes(
        &self,
        request: flame_rpc::ListVolumesRequest,
    ) -> Result<flame_rpc::VolumeList, Status> {
        self.requests.lock().unwrap().push(request);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected list request")
    }
    async fn list_applications(
        &self,
        _: flame_rpc::ListApplicationsRequest,
    ) -> Result<flame_rpc::ApplicationList, Status> {
        unreachable!()
    }
    async fn list_sessions(
        &self,
        _: flame_rpc::ListSessionsRequest,
    ) -> Result<flame_rpc::SessionList, Status> {
        unreachable!()
    }
}

fn volume_page(limit: i32, volumes: Vec<flame_rpc::Volume>) -> flame_rpc::VolumeList {
    flame_rpc::VolumeList {
        paging: Some(flame_rpc::Paging {
            limit,
            number: 1,
            total: Some(volumes.len() as u64),
        }),
        volumes,
    }
}

#[tokio::test]
async fn volume_gc_batches_sorted_unique_names_and_validates_every_page_before_retiring() {
    let root = tempfile::tempdir().unwrap();
    let lookup = Arc::new(ListLookup {
        requests: StdMutex::new(Vec::new()),
        responses: StdMutex::new(Default::default()),
    });
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    // Reverse insertion order, plus an old generation sharing a name: requests
    // must be sorted, deduplicated and bounded independently of mount count.
    let mut last = volume();
    for index in (0..1001).rev() {
        let mut current = volume();
        current.attributes.name = format!("volume-{index:04}");
        cache.acquire(current.clone()).await.unwrap();
        if index == 1000 {
            last = current;
        }
    }
    let mut old = last.clone();
    old.id = uuid::Uuid::new_v4().to_string();
    cache.acquire(old).await.unwrap();
    let live_last: flame_rpc::Volume = (&last).into();
    let mut malformed = Vec::new();
    let mut page = volume_page(1, vec![]);
    page.paging = None;
    malformed.push(page);
    let mut page = volume_page(1, vec![]);
    page.paging.as_mut().unwrap().total = None;
    malformed.push(page);
    let mut page = volume_page(1, vec![]);
    page.paging.as_mut().unwrap().total = Some(1);
    malformed.push(page);
    let mut page = volume_page(1, vec![]);
    page.paging.as_mut().unwrap().number = 2;
    malformed.push(page);
    malformed.push(volume_page(2, vec![]));
    malformed.push(volume_page(1, vec![live_last.clone(), live_last.clone()]));
    let mut record = live_last.clone();
    record.id = "invalid-uuid".into();
    malformed.push(volume_page(1, vec![record]));
    let mut record = live_last.clone();
    record.attributes.as_mut().unwrap().name = "unrequested".into();
    malformed.push(volume_page(1, vec![record]));
    let mut record = live_last.clone();
    record.attributes = None;
    malformed.push(volume_page(1, vec![record]));
    let mut record = live_last.clone();
    record.state = i32::MAX;
    malformed.push(volume_page(1, vec![record]));
    let mut responses = malformed.into_iter().map(Ok).collect::<Vec<_>>();
    responses.push(Err(Status::unavailable("second batch unavailable")));
    responses.push(Err(Status::not_found(
        "list failure is not an absent volume",
    )));
    for response in responses {
        // The first complete page says 1000 volumes are absent. A bad later
        // page must prevent all 1002 existing publications from being retired.
        lookup
            .responses
            .lock()
            .unwrap()
            .extend([Ok(volume_page(1000, vec![])), response]);
        assert!(collector(lookup.clone()).volume_gc(&cache).await.is_err());
        assert!(node.unpublications.lock().unwrap().is_empty());
        assert_eq!(cache.publications().await.len(), 1002);
        let requests = std::mem::take(&mut *lookup.requests.lock().unwrap());
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].names,
            (0..1000)
                .map(|i| format!("volume-{i:04}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(requests[1].names, ["volume-1000"]);
        for request in requests {
            assert_eq!(
                request.paging,
                Some(flame_rpc::Paging {
                    limit: request.names.len() as i32,
                    number: 1,
                    total: None,
                })
            );
        }
    }
    lookup.responses.lock().unwrap().extend([
        Ok(volume_page(1000, vec![])),
        Ok(volume_page(1, vec![live_last])),
    ]);
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    // Retain the listed UUID and retire both absent names and the old UUID.
    assert_eq!(node.unpublications.lock().unwrap().len(), 1001);
    assert_eq!(cache.publications().await.len(), 1);
    assert!(cache.publications().await.contains_key(&last.id));
}

#[tokio::test]
async fn pending_cleanup_retries_before_listing_failure_and_empty_cache_needs_no_list() {
    let root = tempfile::tempdir().unwrap();
    let lookup = Arc::new(ListLookup {
        requests: StdMutex::new(Vec::new()),
        responses: StdMutex::new(Default::default()),
    });
    let node = Arc::new(FakeNode::default());
    let cache = manager(root.path(), node.clone(), lookup.clone()).await;
    collector(lookup.clone()).volume_gc(&cache).await.unwrap();
    assert!(lookup.requests.lock().unwrap().is_empty());
    let pending = volume();
    node.fail_publish.store(true, Ordering::SeqCst);
    assert!(cache.acquire(pending.clone()).await.is_err());
    node.fail_publish.store(false, Ordering::SeqCst);
    let mut healthy = volume();
    healthy.attributes.name = "healthy".into();
    cache.acquire(healthy.clone()).await.unwrap();
    lookup
        .responses
        .lock()
        .unwrap()
        .push_back(Err(Status::unavailable("frontend unavailable")));
    assert!(collector(lookup.clone()).volume_gc(&cache).await.is_err());
    assert_eq!(node.unpublications.lock().unwrap().len(), 1);
    assert_eq!(node.unpublications.lock().unwrap()[0].0, pending.id);
    let publications = cache.publications().await;
    assert_eq!(publications.len(), 1);
    assert!(publications[&healthy.id].is_some());
    let requests = lookup.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].names, ["healthy"]);
}
