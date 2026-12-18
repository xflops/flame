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
use common::apis::{
    normalize_volume_name, ExecutorState, Node, NodeState, SessionAttributes, SessionState,
    VolumeAttributes, VolumeMount,
};
use common::ctx::FlameClusterContext;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use stdng::lock_ptr;

#[derive(Default)]
struct Backend {
    handles: Mutex<HashMap<String, String>>,
    creates: AtomicUsize,
    deletes: AtomicUsize,
    lose_create: AtomicBool,
    lose_delete: AtomicBool,
}

#[async_trait::async_trait]
impl Controller for Backend {
    async fn identity(&self) -> Result<String, FlameError> {
        Ok("nfs.csi.k8s.io".into())
    }
    async fn provision(&self, volume: &Volume) -> Result<Volume, FlameError> {
        assert_eq!(volume.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
        self.creates.fetch_add(1, Ordering::SeqCst);
        let handle = self
            .handles
            .lock()
            .unwrap()
            .entry(volume.id.clone())
            .or_insert_with(|| format!("handle-{}", volume.id))
            .clone();
        if self.lose_create.swap(false, Ordering::SeqCst) {
            return Err(FlameError::Network("lost CreateVolume response".into()));
        }
        let mut provisioned = volume.clone();
        provisioned.driver_name = Some("nfs.csi.k8s.io".into());
        provisioned.volume_handle = Some(handle);
        provisioned.volume_context = HashMap::from([("opaque".into(), "KeepCase".into())]);
        provisioned.capacity_bytes = None;
        Ok(provisioned)
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.handles.lock().unwrap().remove(&volume.id);
        if self.lose_delete.swap(false, Ordering::SeqCst) {
            return Err(FlameError::Network("lost DeleteVolume response".into()));
        }
        Ok(())
    }
}

fn attrs(name: &str) -> VolumeAttributes {
    VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn configured_drivers_are_cached_per_manager_without_contacting_backend() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("controller.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", tempfile::tempdir().unwrap().keep().display());
    context.cluster.volumes.insert(
        "nfs".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: format!("unix://{}", socket.display()),
            parameters: HashMap::new(),
        },
    );
    context.cluster.volumes.insert(
        "other".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: "tcp://127.0.0.1:1".into(),
            parameters: HashMap::new(),
        },
    );
    let storage = common::storage::new_ptr(&context).await.unwrap();
    let controller = crate::controller::new_ptr(storage);
    let manager = VolumeManager::new(controller.clone());
    assert_eq!(manager.drivers.len(), 2);
    assert!(manager
        .drivers
        .values()
        .all(|driver| driver.get().is_none()));

    let first = Volume::new(attrs("first"));
    let second = Volume::new(attrs("second"));
    let (left, right) = tokio::join!(manager.driver(&first), manager.driver(&second));
    let left = left.unwrap();
    assert!(Arc::ptr_eq(&left, &right.unwrap()));
    assert!(Arc::ptr_eq(&left, &manager.driver(&first).await.unwrap()));
    let mut other = Volume::new(attrs("other"));
    other.attributes.driver = "other".into();
    assert!(!Arc::ptr_eq(&left, &manager.driver(&other).await.unwrap()));
    let replacement = VolumeManager::new(controller);
    assert!(!Arc::ptr_eq(
        &left,
        &replacement.driver(&first).await.unwrap()
    ));
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[tokio::test]
async fn driver_lookup_rejects_missing_and_invalid_configuration() {
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", tempfile::tempdir().unwrap().keep().display());
    context.cluster.volumes.insert(
        "nfs".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: "http://127.0.0.1:1".into(),
            parameters: HashMap::new(),
        },
    );
    let storage = common::storage::new_ptr(&context).await.unwrap();
    // Malformed endpoints remain a frontend validation error, not a failure
    // to construct the service. No controller is cached for invalid config.
    let manager = VolumeManager::new(crate::controller::new_ptr(storage));
    let mut volume = Volume::new(attrs("data"));
    assert!(matches!(
        manager.driver(&volume).await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert!(manager.drivers["nfs"].get().is_none());
    volume.attributes.driver = "missing".into();
    assert!(matches!(
        manager.driver(&volume).await,
        Err(FlameError::InvalidConfig(message)) if message.contains("missing")
    ));
}

#[tokio::test]
async fn injected_driver_overrides_configured_factory_and_is_reused() {
    let backend = Arc::new(Backend::default());
    let expected: Arc<dyn Controller> = backend.clone();
    let manager = setup_storage(backend).await;
    let volume = Volume::new(attrs("data"));
    assert!(Arc::ptr_eq(
        &expected,
        &manager.driver(&volume).await.unwrap()
    ));
    assert!(Arc::ptr_eq(
        &expected,
        &manager.driver(&volume).await.unwrap()
    ));
}

async fn create_intent(
    manager: &VolumeManager,
    attributes: VolumeAttributes,
) -> Result<Volume, FlameError> {
    manager
        .controller
        .create_volume(&Volume::new(attributes))
        .await
}

async fn get_volume(manager: &VolumeManager, name: &str) -> Result<Volume, FlameError> {
    let name = normalize_volume_name(name)?;
    manager
        .controller
        .get_volume(&name)
        .await?
        .ok_or_else(|| FlameError::NotFound(format!("volume <{name}> not found")))
}

async fn request_delete(manager: &VolumeManager, name: &str) -> Result<(), FlameError> {
    let name = normalize_volume_name(name)?;
    if let Some(volume) = manager.controller.get_volume(&name).await? {
        manager
            .controller
            .update_volume_state(&volume, VolumeState::Deleting)
            .await?;
    }
    Ok(())
}

fn mounts() -> HashMap<String, VolumeMount> {
    HashMap::from([(
        "data".into(),
        VolumeMount {
            source: None,
            mount_path: "/Data".into(),
            read_only: false,
        },
    )])
}

fn session(id: &str) -> SessionAttributes {
    SessionAttributes {
        recoverable: true,
        id: id.into(),
        application: "app".into(),
        volumes: mounts(),
        common_data: None,
        min_instances: 0,
        max_instances: None,
        priority: 0,
        resreq: Some(common::apis::ResourceRequirement::default()),
        batch_size: 1,
        tokens: Default::default(),
        ..Default::default()
    }
}

async fn setup(path: &std::path::Path, backend: Arc<Backend>) -> VolumeManager {
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", path.display());
    context.cluster.volumes.insert(
        "nfs".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: "unix:///unused/controller.sock".into(),
            parameters: HashMap::new(),
        },
    );
    let storage = common::storage::new_ptr(&context).await.unwrap();
    storage.load_data().await.unwrap();
    let mut manager = VolumeManager::new(crate::controller::new_ptr(storage));
    manager
        .drivers
        .insert("nfs".into(), OnceCell::new_with(Some(backend)));
    manager
}

#[tokio::test]
async fn create_accepts_intent_and_retries_keep_uuid_after_lost_reply_and_restart() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    backend.lose_create.store(true, Ordering::SeqCst);
    let manager = setup(directory.path(), backend.clone()).await;
    let accepted = create_intent(&manager, attrs("DATA")).await.unwrap();
    assert_eq!(accepted.state, VolumeState::Provisioning);
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    manager.reconcile_once().await.unwrap();
    let pending = get_volume(&manager, "Data").await.unwrap();
    assert_eq!(pending.id, accepted.id);
    assert_eq!(pending.state, VolumeState::Provisioning);
    assert_eq!(pending.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
    assert_eq!(pending.events.len(), 1);
    assert_eq!(pending.events[0].code, 2001);
    assert_eq!(backend.handles.lock().unwrap().len(), 1);
    let recovered = setup(directory.path(), backend.clone()).await;
    recovered.reconcile_once().await.unwrap();
    let ready = get_volume(&recovered, "DATA").await.unwrap();
    assert_eq!(ready.id, accepted.id);
    assert_eq!(ready.state, VolumeState::Ready);
    assert_eq!(ready.events.len(), 1);
    assert_eq!(ready.volume_context["opaque"], "KeepCase");
    assert_eq!(
        create_intent(&recovered, attrs("Data")).await.unwrap().id,
        ready.id
    );
    let mut incompatible = attrs("data");
    incompatible.read_only = true;
    assert!(matches!(
        create_intent(&recovered, incompatible).await,
        Err(FlameError::AlreadyExist(_))
    ));
    assert_eq!(backend.creates.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn deletion_accepts_intent_and_reconciles_lost_create_and_delete_replies() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    backend.lose_create.store(true, Ordering::SeqCst);
    let manager = setup(directory.path(), backend.clone()).await;
    let original = create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    backend.lose_delete.store(true, Ordering::SeqCst);
    request_delete(&manager, "DATA").await.unwrap();
    assert_eq!(
        get_volume(&manager, "data").await.unwrap().state,
        VolumeState::Deleting
    );
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    assert!(create_intent(&manager, attrs("data")).await.is_err());
    manager.reconcile_once().await.unwrap();
    assert!(backend.handles.lock().unwrap().is_empty());
    let deleting = get_volume(&manager, "data").await.unwrap();
    assert_eq!(deleting.id, original.id);
    assert_eq!(deleting.state, VolumeState::Deleting);
    assert!(deleting.volume_handle.is_some());
    assert_eq!(deleting.events.last().unwrap().code, 2002);
    let recovered = setup(directory.path(), backend.clone()).await;
    recovered.reconcile_once().await.unwrap();
    assert!(matches!(
        get_volume(&recovered, "data").await,
        Err(FlameError::NotFound(_))
    ));
    request_delete(&recovered, "data").await.unwrap();
    let replacement = create_intent(&recovered, attrs("data")).await.unwrap();
    assert_ne!(replacement.id, original.id);
    assert!(replacement.events.is_empty());
    assert_eq!(replacement.state, VolumeState::Provisioning);
    recovered.reconcile_once().await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn deletion_rejects_live_sessions_and_uncertain_executor_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let session_id = uuid::Uuid::new_v4().to_string();
    manager
        .storage()
        .create_session(session(&session_id))
        .await
        .unwrap();
    for state in [
        SessionState::Open,
        SessionState::Suspending,
        SessionState::Suspended,
    ] {
        manager
            .storage()
            .update_session_state(session_id.clone(), state)
            .await
            .unwrap();
        assert!(request_delete(&manager, "data").await.is_err());
        assert_eq!(
            get_volume(&manager, "data").await.unwrap().state,
            VolumeState::Ready
        );
    }
    manager
        .storage()
        .register_node(&Node {
            name: "node".into(),
            state: NodeState::Ready,
            ..Default::default()
        })
        .await
        .unwrap();
    let mut executor = manager
        .storage()
        .create_executor("node".into(), session_id.clone())
        .await
        .unwrap();
    executor.volumes = mounts();
    executor.state = ExecutorState::Binding;
    manager.storage().update_executor(&executor).await.unwrap();
    manager.storage().close_session(session_id).await.unwrap();
    assert!(request_delete(&manager, "data").await.is_err());
    let recovered = setup(directory.path(), backend.clone()).await;
    let current = recovered
        .storage()
        .get_executor_ptr(executor.id.clone())
        .unwrap();
    assert_eq!(lock_ptr!(current).unwrap().state, ExecutorState::Binding);
    assert_eq!(lock_ptr!(current).unwrap().volumes, mounts());
    assert!(recovered
        .storage()
        .delete_executors(&[executor.clone()])
        .await
        .unwrap()
        .is_empty());
    executor.ssn_id = None;
    executor.state = ExecutorState::Released;
    recovered
        .storage()
        .update_executor(&executor)
        .await
        .unwrap();
    assert!(recovered
        .storage()
        .delete_executor(executor.id.clone())
        .await
        .is_err());
    assert!(request_delete(&recovered, "data").await.is_err());
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    executor.volumes.clear();
    recovered
        .storage()
        .update_executor(&executor)
        .await
        .unwrap();
    recovered
        .storage()
        .delete_executor(executor.id)
        .await
        .unwrap();
    request_delete(&recovered, "data").await.unwrap();
    assert_eq!(
        get_volume(&recovered, "data").await.unwrap().state,
        VolumeState::Deleting
    );
    recovered.reconcile_once().await.unwrap();
    assert!(matches!(
        get_volume(&recovered, "data").await,
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn concurrent_aliases_reserve_one_pointer_without_calling_csi() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    let (left, right, other) = tokio::join!(
        create_intent(&manager, attrs("Data")),
        create_intent(&manager, attrs("DATA")),
        create_intent(&manager, attrs("other"))
    );
    assert_eq!(left.unwrap().id, right.unwrap().id);
    assert_eq!(other.unwrap().name(), "other");
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    assert!(Arc::ptr_eq(
        &manager.storage().get_volume_ptr("Data").await.unwrap(),
        &manager.storage().get_volume_ptr("DATA").await.unwrap()
    ));
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), 2);
    assert_eq!(
        manager.controller.list_volumes(None).await.unwrap().len(),
        2
    );
}

async fn setup_storage(backend: Arc<Backend>) -> VolumeManager {
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", tempfile::tempdir().unwrap().keep().display());
    context.cluster.volumes.insert(
        "nfs".into(),
        common::ctx::FlameVolumeDriver {
            endpoint: "unix:///unused/controller.sock".into(),
            parameters: HashMap::new(),
        },
    );
    let storage = common::storage::new_ptr(&context).await.unwrap();
    storage.load_data().await.unwrap();
    let mut manager = VolumeManager::new(crate::controller::new_ptr(storage));
    manager
        .drivers
        .insert("nfs".into(), OnceCell::new_with(Some(backend)));
    manager
}

#[tokio::test]
async fn filesystem_storage_accepts_intent_and_reconciles_backend_lifecycle() {
    let backend = Arc::new(Backend::default());
    let manager = setup_storage(backend.clone()).await;
    let accepted = create_intent(&manager, attrs("DATA")).await.unwrap();
    assert_eq!(accepted.state, VolumeState::Provisioning);
    assert_eq!(get_volume(&manager, "Data").await.unwrap().id, accepted.id);
    assert_eq!(
        manager.controller.list_volumes(None).await.unwrap().len(),
        1
    );
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    assert!(backend.handles.lock().unwrap().is_empty());

    manager.reconcile_once().await.unwrap();
    let ready = get_volume(&manager, "DATA").await.unwrap();
    assert_eq!(ready.id, accepted.id);
    assert_eq!(ready.state, VolumeState::Ready);
    assert_eq!(ready.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
    assert_eq!(ready.volume_handle, Some(format!("handle-{}", accepted.id)));
    assert_eq!(ready.volume_context["opaque"], "KeepCase");
    assert_eq!(backend.creates.load(Ordering::SeqCst), 1);
    assert_eq!(backend.handles.lock().unwrap().len(), 1);
    assert_eq!(
        create_intent(&manager, attrs("data")).await.unwrap().id,
        ready.id
    );
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), 1);

    request_delete(&manager, "DATA").await.unwrap();
    assert_eq!(
        get_volume(&manager, "data").await.unwrap().state,
        VolumeState::Deleting
    );
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    manager.reconcile_once().await.unwrap();
    assert!(matches!(
        get_volume(&manager, "data").await,
        Err(FlameError::NotFound(_))
    ));
    assert!(manager
        .controller
        .list_volumes(None)
        .await
        .unwrap()
        .is_empty());
    assert!(backend.handles.lock().unwrap().is_empty());
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
    request_delete(&manager, "data").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn filesystem_storage_restart_preserves_metadata_and_backend_ownership() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let original = {
        let manager = setup(directory.path(), backend.clone()).await;
        let accepted = create_intent(&manager, attrs("data")).await.unwrap();
        manager.reconcile_once().await.unwrap();
        assert_eq!(
            get_volume(&manager, "data").await.unwrap().state,
            VolumeState::Ready
        );
        accepted
    };
    let restarted = setup(directory.path(), backend.clone()).await;
    let recovered = get_volume(&restarted, "data").await.unwrap();
    assert_eq!(recovered.id, original.id);
    assert_eq!(recovered.state, VolumeState::Ready);
    assert_eq!(
        restarted.controller.list_volumes(None).await.unwrap().len(),
        1
    );
    restarted.reconcile_once().await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), 1);
    assert_eq!(backend.handles.lock().unwrap().len(), 1);
    request_delete(&restarted, "data").await.unwrap();
    restarted.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
    assert!(backend.handles.lock().unwrap().is_empty());
}

#[tokio::test]
async fn deletion_rechecks_sessions_added_after_the_request_before_backend_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    request_delete(&manager, "data").await.unwrap();
    // Storage persists references; the scheduler decides whether they can run.
    let id = uuid::Uuid::new_v4().to_string();
    manager
        .storage()
        .create_session(session(&id))
        .await
        .unwrap();
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    assert_eq!(
        get_volume(&manager, "data").await.unwrap().state,
        VolumeState::Deleting
    );
    manager.storage().close_session(id).await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
    assert!(matches!(
        get_volume(&manager, "data").await,
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn deletion_is_rejected_if_any_session_still_uses_the_volume() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    manager
        .storage()
        .create_session(session(&first))
        .await
        .unwrap();
    manager
        .storage()
        .create_session(session(&second))
        .await
        .unwrap();
    manager.storage().close_session(first).await.unwrap();
    assert!(request_delete(&manager, "data").await.is_err());
    assert_eq!(
        get_volume(&manager, "data").await.unwrap().state,
        VolumeState::Ready
    );
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    manager.storage().close_session(second).await.unwrap();
    request_delete(&manager, "data").await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
}

struct PausingBackend {
    backend: Backend,
    pause: AtomicBool,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Controller for PausingBackend {
    async fn identity(&self) -> Result<String, FlameError> {
        self.backend.identity().await
    }
    async fn provision(&self, volume: &Volume) -> Result<Volume, FlameError> {
        let provisioned = self.backend.provision(volume).await?;
        if volume.name() == "slow" && self.pause.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(provisioned)
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        self.backend.delete(volume).await
    }
}

async fn pausing_manager(path: &std::path::Path) -> (Arc<VolumeManager>, Arc<PausingBackend>) {
    let mut manager = setup(path, Arc::new(Backend::default())).await;
    let driver = Arc::new(PausingBackend {
        backend: Backend::default(),
        pause: AtomicBool::new(true),
        started: Default::default(),
        release: Default::default(),
    });
    manager
        .drivers
        .insert("nfs".into(), OnceCell::new_with(Some(driver.clone())));
    (Arc::new(manager), driver)
}

#[tokio::test]
async fn delete_during_create_preserves_deleting_and_does_not_block_metadata_or_other_volumes() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, driver) = pausing_manager(directory.path()).await;
    let original = create_intent(&manager, attrs("slow")).await.unwrap();
    create_intent(&manager, attrs("other")).await.unwrap();
    let worker = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.reconcile_once().await })
    };
    driver.started.notified().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if get_volume(&manager, "other").await.unwrap().state == VolumeState::Ready {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            manager.controller.list_volumes(None).await.unwrap().len(),
            2
        );
        request_delete(&manager, "slow").await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(
        get_volume(&manager, "slow").await.unwrap().state,
        VolumeState::Deleting
    );
    driver.release.notify_one();
    worker.await.unwrap().unwrap();
    let deleting = get_volume(&manager, "slow").await.unwrap();
    assert_eq!(deleting.id, original.id);
    assert_eq!(deleting.state, VolumeState::Deleting);
    assert!(deleting.volume_handle.is_some());
    manager.reconcile_once().await.unwrap();
    assert!(!driver
        .backend
        .handles
        .lock()
        .unwrap()
        .contains_key(&original.id));
    assert_eq!(driver.backend.handles.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelled_worker_recovers_backend_before_deleting() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, driver) = pausing_manager(directory.path()).await;
    let original = create_intent(&manager, attrs("slow")).await.unwrap();
    let worker = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.reconcile_once().await })
    };
    driver.started.notified().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    request_delete(&manager, "slow").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert!(!driver
        .backend
        .handles
        .lock()
        .unwrap()
        .contains_key(&original.id));
    assert!(matches!(
        get_volume(&manager, "slow").await,
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(driver.backend.creates.load(Ordering::SeqCst), 2);
}

struct RejectedBackend(Backend);
#[async_trait::async_trait]
impl Controller for RejectedBackend {
    async fn identity(&self) -> Result<String, FlameError> {
        self.0.identity().await
    }
    async fn provision(&self, volume: &Volume) -> Result<Volume, FlameError> {
        self.0.provision(volume).await?;
        Err(FlameError::InvalidState(
            "created volume failed capability validation".into(),
        ))
    }
    async fn recover(&self, volume: &Volume) -> Result<Volume, FlameError> {
        self.0.provision(volume).await
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        self.0.delete(volume).await
    }
}

#[tokio::test]
async fn failed_readiness_does_not_prevent_explicit_backend_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let mut manager = setup(directory.path(), Arc::new(Backend::default())).await;
    let driver = Arc::new(RejectedBackend(Backend::default()));
    manager
        .drivers
        .insert("nfs".into(), OnceCell::new_with(Some(driver.clone())));
    create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert_eq!(driver.0.handles.lock().unwrap().len(), 1);
    assert!(get_volume(&manager, "data")
        .await
        .unwrap()
        .volume_handle
        .is_none());
    request_delete(&manager, "data").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert!(driver.0.handles.lock().unwrap().is_empty());
    assert_eq!(driver.0.deletes.load(Ordering::SeqCst), 1);
    assert!(matches!(
        get_volume(&manager, "data").await,
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn deleting_unstarted_intent_does_not_contact_csi() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    create_intent(&manager, attrs("data")).await.unwrap();
    request_delete(&manager, "data").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert!(matches!(
        get_volume(&manager, "data").await,
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
}

struct SuppliedState {
    controller: ControllerPtr,
    client: Arc<dyn Controller>,
    volume: Volume,
    calls: Arc<AtomicUsize>,
    result: Option<Result<Volume, FlameError>>,
}

#[tokio::test]
async fn run_reconciles_pending_intent_and_stays_running() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = Arc::new(setup(directory.path(), backend.clone()).await);
    create_intent(&manager, attrs("data")).await.unwrap();
    let worker = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.run().await })
    };
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if get_volume(&manager, "data").await.unwrap().state == VolumeState::Ready {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let stayed_running = !worker.is_finished();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    result.unwrap();
    assert!(stayed_running);
    assert_eq!(backend.creates.load(Ordering::SeqCst), 1);
}

#[async_trait::async_trait]
impl states::State for SuppliedState {
    fn controller(&self) -> &ControllerPtr {
        &self.controller
    }

    fn client(&self) -> &Arc<dyn Controller> {
        &self.client
    }

    fn volume(&self) -> &Volume {
        &self.volume
    }

    async fn execute(&mut self) -> Result<Volume, FlameError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.take().expect("state executes only once")
    }
}

#[tokio::test]
async fn supplied_state_executes_once_and_preserves_result_or_error() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    let volume = Volume::new(attrs("result"));
    let calls = Arc::new(AtomicUsize::new(0));
    let result = (Box::new(SuppliedState {
        controller: manager.controller.clone(),
        client: backend.clone(),
        volume: volume.clone(),
        calls: calls.clone(),
        result: Some(Ok(volume.clone())),
    }) as Box<dyn states::State>)
        .execute()
        .await
        .unwrap();
    assert_eq!(result.id, volume.id);
    assert_eq!(result.attributes, volume.attributes);
    assert_eq!(result.events, volume.events);
    assert_eq!(result.state, volume.state);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let error = (Box::new(SuppliedState {
        controller: manager.controller.clone(),
        client: backend.clone(),
        volume: volume.clone(),
        calls: calls.clone(),
        result: Some(Err(FlameError::VersionMismatch("original error".into()))),
    }) as Box<dyn states::State>)
        .execute()
        .await
        .unwrap_err();
    assert!(matches!(error, FlameError::VersionMismatch(message) if message == "original error"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    assert!(manager
        .controller
        .list_volumes(None)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn ready_state_returns_volume_without_backend_or_metadata_updates() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let ready = get_volume(&manager, "data").await.unwrap();
    let result = states::from(manager.controller.clone(), backend.clone(), ready.clone())
        .execute()
        .await
        .unwrap();
    assert_eq!(result, ready);
    assert_eq!(get_volume(&manager, "data").await.unwrap(), ready);
    assert_eq!(backend.creates.load(Ordering::SeqCst), 1);
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn failed_state_recovers_same_identity_and_preserves_events() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    backend.lose_create.store(true, Ordering::SeqCst);
    let manager = setup(directory.path(), backend.clone()).await;
    let original = create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let pending = get_volume(&manager, "data").await.unwrap();
    assert_eq!(pending.events.len(), 1);
    let failed = manager
        .controller
        .update_volume_state(&pending, VolumeState::Failed)
        .await
        .unwrap();
    let result = states::from(manager.controller.clone(), backend.clone(), failed)
        .execute()
        .await
        .unwrap();
    assert_eq!(result.id, original.id);
    assert_eq!(result.state, VolumeState::Ready);
    assert_eq!(result.driver_name, pending.driver_name);
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].code, pending.events[0].code);
    assert_eq!(result.events[0].message, pending.events[0].message);
    assert_eq!(
        result.events[0].creation_time,
        pending.events[0].creation_time
    );
    assert_eq!(backend.handles.lock().unwrap().len(), 1);
    assert_eq!(backend.creates.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn stale_deleting_state_does_not_delete_a_current_ready_volume() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let ready = get_volume(&manager, "data").await.unwrap();
    let mut observed = ready.clone();
    observed.state = VolumeState::Deleting;
    let result = states::from(manager.controller.clone(), backend.clone(), observed)
        .execute()
        .await
        .unwrap();
    assert_eq!(result, ready);
    assert_eq!(get_volume(&manager, "data").await.unwrap(), ready);
    assert_eq!(backend.handles.lock().unwrap().len(), 1);
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
}

struct AlteredSnapshotBackend(Backend);

#[tokio::test]
async fn slow_first_page_allows_same_page_progress_but_blocks_later_pages() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, driver) = pausing_manager(directory.path()).await;
    create_intent(&manager, attrs("slow")).await.unwrap();
    let count = common::apis::DEFAULT_LIST_LIMITATION + 5;
    for index in 0..count {
        create_intent(&manager, attrs(&format!("tail-{index:03}")))
            .await
            .unwrap();
    }
    let worker = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.reconcile_once().await })
    };
    driver.started.notified().await;
    let progress = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if get_volume(
                &manager,
                &format!("tail-{:03}", common::apis::DEFAULT_LIST_LIMITATION - 2),
            )
            .await
            .unwrap()
            .state
                == VolumeState::Ready
            {
                break;
            }
            // Avoid letting repeated filesystem reads starve reconciliation.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let later_page = get_volume(&manager, &format!("tail-{:03}", count - 1))
        .await
        .unwrap();
    let later_page_started = driver
        .backend
        .handles
        .lock()
        .unwrap()
        .contains_key(&later_page.id);
    let first_page_creates = driver.backend.creates.load(Ordering::SeqCst);
    driver.release.notify_one();
    worker.await.unwrap().unwrap();
    progress.unwrap();
    assert_eq!(later_page.state, VolumeState::Provisioning);
    assert!(!later_page_started);
    assert_eq!(first_page_creates, common::apis::DEFAULT_LIST_LIMITATION);
    assert_eq!(
        get_volume(&manager, later_page.name()).await.unwrap().state,
        VolumeState::Ready
    );
    assert_eq!(driver.backend.creates.load(Ordering::SeqCst), count + 1);
}

#[tokio::test]
async fn paged_reconciliation_reaches_later_volumes_without_repeating_failed_deletes() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    let count = common::apis::DEFAULT_LIST_LIMITATION * 2 + 5;
    for index in 0..count {
        create_intent(&manager, attrs(&format!("data-{index:03}")))
            .await
            .unwrap();
    }
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), count);
    let ready = manager.controller.list_volumes(None).await.unwrap();
    assert_eq!(ready.len(), count);
    assert!(ready
        .iter()
        .all(|volume| volume.state == VolumeState::Ready));
    for volume in ready {
        request_delete(&manager, volume.name()).await.unwrap();
    }
    backend.lose_delete.store(true, Ordering::SeqCst);
    manager.reconcile_once().await.unwrap();
    // The uncertain deletion stays pending without a within-pass retry.
    // Successful deletions shift unread offsets; skipped volumes wait for a
    // later periodic pass, which starts again at page one.
    assert_eq!(
        backend.deletes.load(Ordering::SeqCst),
        common::apis::DEFAULT_LIST_LIMITATION + 6
    );
    let remaining = manager.controller.list_volumes(None).await.unwrap();
    assert_eq!(remaining.len(), common::apis::DEFAULT_LIST_LIMITATION);
    assert!(remaining
        .iter()
        .all(|volume| volume.state == VolumeState::Deleting));
    let failed = remaining
        .iter()
        .filter(|volume| !volume.events.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].events.len(), 1);
    assert_eq!(failed[0].events[0].code, 2002);
    assert_eq!(
        backend.handles.lock().unwrap().len(),
        common::apis::DEFAULT_LIST_LIMITATION - 1
    );
    assert!(!backend.handles.lock().unwrap().contains_key(&failed[0].id));
    for _ in 1..4 {
        if manager
            .controller
            .list_volumes(None)
            .await
            .unwrap()
            .is_empty()
        {
            break;
        }
        manager.reconcile_once().await.unwrap();
    }
    assert_eq!(backend.deletes.load(Ordering::SeqCst), count + 1);
    assert!(manager
        .controller
        .list_volumes(None)
        .await
        .unwrap()
        .is_empty());
    assert!(backend.handles.lock().unwrap().is_empty());
}

struct CommittedRemovalErrorBackend {
    backend: Arc<Backend>,
    controller: ControllerPtr,
    fail_ids: HashSet<String>,
    attempts: Mutex<HashMap<String, usize>>,
    errors: AtomicUsize,
}

#[async_trait::async_trait]
impl Controller for CommittedRemovalErrorBackend {
    async fn identity(&self) -> Result<String, FlameError> {
        self.backend.identity().await
    }

    async fn provision(&self, volume: &Volume) -> Result<Volume, FlameError> {
        self.backend.provision(volume).await
    }

    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        {
            let mut attempts = self.attempts.lock().unwrap();
            *attempts.entry(volume.id.clone()).or_default() += 1;
        }
        self.backend.delete(volume).await?;
        if self.fail_ids.contains(&volume.id) {
            self.controller.delete_volume(volume.id()).await?;
            self.errors.fetch_add(1, Ordering::SeqCst);
            return Err(FlameError::Network(
                "metadata removal committed before error".into(),
            ));
        }
        Ok(())
    }
}

#[tokio::test]
async fn paged_reconciliation_cleans_up_on_later_pass_after_metadata_removal_returns_error() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let mut manager = setup(directory.path(), backend.clone()).await;
    let count = common::apis::DEFAULT_LIST_LIMITATION + 5;
    for index in 0..count {
        create_intent(&manager, attrs(&format!("data-{index:03}")))
            .await
            .unwrap();
    }
    manager.reconcile_once().await.unwrap();
    let filter = VolumeFilter::new().with_paging(Paging::new());
    let first_page = manager
        .controller
        .list_volumes(Some(&filter))
        .await
        .unwrap();
    let driver = Arc::new(CommittedRemovalErrorBackend {
        backend: backend.clone(),
        controller: manager.controller.clone(),
        fail_ids: first_page.into_iter().map(|volume| volume.id).collect(),
        attempts: Default::default(),
        errors: Default::default(),
    });
    assert_eq!(driver.fail_ids.len(), common::apis::DEFAULT_LIST_LIMITATION);
    manager
        .drivers
        .insert("nfs".into(), OnceCell::new_with(Some(driver.clone())));
    for index in 0..count {
        request_delete(&manager, &format!("data-{index:03}"))
            .await
            .unwrap();
    }

    manager.reconcile_once().await.unwrap();
    // Every first-page execution returns an error after removing its original
    // UUID. Offset paging skips the five later volumes until the next pass.
    assert_eq!(
        driver.errors.load(Ordering::SeqCst),
        common::apis::DEFAULT_LIST_LIMITATION
    );
    assert_eq!(
        backend.deletes.load(Ordering::SeqCst),
        common::apis::DEFAULT_LIST_LIMITATION
    );
    let remaining = manager.controller.list_volumes(None).await.unwrap();
    assert_eq!(remaining.len(), 5);
    assert!(remaining.iter().all(|volume| {
        volume.state == VolumeState::Deleting
            && volume.events.is_empty()
            && !driver.fail_ids.contains(&volume.id)
    }));
    {
        let attempts = driver.attempts.lock().unwrap();
        assert_eq!(attempts.len(), common::apis::DEFAULT_LIST_LIMITATION);
        assert!(driver
            .fail_ids
            .iter()
            .all(|id| attempts.get(id) == Some(&1)));
    }
    {
        let handles = backend.handles.lock().unwrap();
        assert_eq!(handles.len(), 5);
        assert!(remaining
            .iter()
            .all(|volume| handles.contains_key(&volume.id)));
    }

    manager.reconcile_once().await.unwrap();
    assert_eq!(
        driver.errors.load(Ordering::SeqCst),
        common::apis::DEFAULT_LIST_LIMITATION
    );
    assert_eq!(backend.deletes.load(Ordering::SeqCst), count);
    {
        let attempts = driver.attempts.lock().unwrap();
        assert_eq!(attempts.len(), count);
        assert!(attempts.values().all(|attempts| *attempts == 1));
    }
    assert!(manager
        .controller
        .list_volumes(None)
        .await
        .unwrap()
        .is_empty());
    assert!(backend.handles.lock().unwrap().is_empty());
}

#[async_trait::async_trait]
impl Controller for AlteredSnapshotBackend {
    async fn identity(&self) -> Result<String, FlameError> {
        self.0.identity().await
    }

    async fn provision(&self, volume: &Volume) -> Result<Volume, FlameError> {
        let mut returned = self.0.provision(volume).await?;
        // Only backend properties are authoritative in an engine reply.
        returned.id = uuid::Uuid::new_v4().to_string();
        returned.attributes = attrs("unrelated");
        returned.state = VolumeState::Failed;
        returned.events.clear();
        Ok(returned)
    }

    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        assert_eq!(volume.state, VolumeState::Deleting);
        assert_ne!(volume.name(), "unrelated");
        assert!(self.0.handles.lock().unwrap().contains_key(&volume.id));
        self.0.delete(volume).await
    }
}

#[tokio::test]
async fn engine_snapshot_metadata_is_not_saved_during_provision_or_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let mut manager = setup(directory.path(), Arc::new(Backend::default())).await;
    let backend = Arc::new(AlteredSnapshotBackend(Backend::default()));
    manager
        .drivers
        .insert("nfs".into(), OnceCell::new_with(Some(backend.clone())));

    let original = create_intent(&manager, attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let ready = get_volume(&manager, "data").await.unwrap();
    assert_eq!(ready.id, original.id);
    assert_eq!(ready.attributes, original.attributes);
    assert_eq!(ready.state, VolumeState::Ready);
    assert_eq!(ready.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
    assert_eq!(ready.capacity_bytes, original.attributes.capacity_bytes);
    assert_eq!(ready.events, original.events);
    assert_eq!(ready.volume_handle, Some(format!("handle-{}", original.id)));
    assert_eq!(
        ready.volume_context.get("opaque").map(String::as_str),
        Some("KeepCase")
    );

    backend.0.lose_create.store(true, Ordering::SeqCst);
    let original = create_intent(&manager, attrs("cleanup")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let pending = get_volume(&manager, "cleanup").await.unwrap();
    assert_eq!(pending.events.len(), 1);
    assert!(pending.volume_handle.is_none());
    request_delete(&manager, "cleanup").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert!(matches!(
        get_volume(&manager, "cleanup").await,
        Err(FlameError::NotFound(_))
    ));
    assert!(!backend.0.handles.lock().unwrap().contains_key(&original.id));
    assert_eq!(backend.0.deletes.load(Ordering::SeqCst), 1);
    assert_eq!(get_volume(&manager, "data").await.unwrap(), ready);
}
