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

use async_trait::async_trait;
use common::apis::{Volume, VolumeAttributes, VolumeMount, VolumeState};
use common::volumes::{Node, Publication, VolumeManager};
use common::FlameError;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type Journal = Vec<Publication>;

#[derive(Default)]
struct FakeNode {
    publishes: AtomicUsize,
    unpublishes: AtomicUsize,
    fail_publish: AtomicBool,
    fail_cleanup: AtomicBool,
    consumers_stopped: Option<Arc<AtomicBool>>,
    journal: PathBuf,
}

#[async_trait]
impl Node for FakeNode {
    async fn publish(
        &self,
        volume: &Volume,
        target: &Path,
        read_only: bool,
    ) -> Result<(), FlameError> {
        let persisted: Journal = serde_json::from_slice(&fs::read(&self.journal).unwrap()).unwrap();
        assert!(
            persisted.iter().any(|entry| entry.volume == *volume
                && entry.source().unwrap() == target
                && entry.mount.read_only == read_only),
            "intent must be durable before RPC"
        );
        self.publishes.fetch_add(1, Ordering::SeqCst);
        fs::create_dir_all(target).unwrap();
        if self.fail_publish.load(Ordering::SeqCst) {
            return Err(FlameError::Network("ambiguous publish response".into()));
        }
        Ok(())
    }

    async fn unpublish(&self, _: &Volume, _: &Path) -> Result<(), FlameError> {
        if let Some(stopped) = &self.consumers_stopped {
            assert!(
                stopped.load(Ordering::SeqCst),
                "runtime users must stop before unpublish"
            );
        }
        self.unpublishes.fetch_add(1, Ordering::SeqCst);
        if self.fail_cleanup.load(Ordering::SeqCst) {
            return Err(FlameError::Network("busy source target".into()));
        }
        Ok(())
    }
}

fn fixture() -> (Volume, HashMap<String, VolumeMount>) {
    let mut volume = Volume::new(VolumeAttributes {
        name: "workspace".into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    });
    volume.state = VolumeState::Ready;
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some("opaque-backend-handle".into());
    (
        volume,
        [(
            "workspace".into(),
            VolumeMount {
                source: None,
                mount_path: "/mnt/workspace".into(),
                read_only: true,
            },
        )]
        .into(),
    )
}

async fn manager(path: &Path, node: Arc<FakeNode>) -> VolumeManager {
    let manager = VolumeManager::prepare(
        path,
        &[("nfs".into(), "unix:///unused/node.sock".into())].into(),
    )
    .await
    .unwrap();
    manager.with_node("unix:///unused/node.sock", node).unwrap()
}

#[tokio::test]
async fn ambiguous_publication_and_failed_cleanup_remain_durable_across_restart() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        fail_publish: AtomicBool::new(true),
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let first = manager(directory.path(), fake.clone()).await;
    let (volume, mounts) = fixture();
    assert!(first.publish("executor", &[volume], &mounts).await.is_err());
    let second = manager(directory.path(), fake.clone()).await;
    assert_eq!(
        fake.unpublishes.load(Ordering::SeqCst),
        0,
        "loading journal must not detach live namespaces"
    );
    fake.fail_cleanup.store(true, Ordering::SeqCst);
    assert!(second.unpublish("executor").await.is_err());
    let saved: Journal = serde_json::from_slice(&fs::read(&fake.journal).unwrap()).unwrap();
    assert_eq!(saved.len(), 1);
    fake.fail_cleanup.store(false, Ordering::SeqCst);
    second.unpublish("executor").await.unwrap();
    assert!(!fake.journal.try_exists().unwrap());
    assert!(!directory
        .path()
        .join("targets/executor")
        .try_exists()
        .unwrap());
}

#[tokio::test]
async fn identical_replay_keeps_source_identity_and_changed_binding_requires_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let manager = manager(directory.path(), fake.clone()).await;
    let (volume, mut mounts) = fixture();
    let first = manager
        .publish("executor", std::slice::from_ref(&volume), &mounts)
        .await
        .unwrap();
    let second = manager
        .publish("executor", std::slice::from_ref(&volume), &mounts)
        .await
        .unwrap();
    assert_eq!(first, second);
    assert!(first[0].mount.read_only);
    mounts.get_mut("workspace").unwrap().mount_path = "/mnt/new".into();
    assert!(manager
        .publish("executor", std::slice::from_ref(&volume), &mounts)
        .await
        .is_err());
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 2);
    manager.unpublish("executor").await.unwrap();
    let rebound = manager
        .publish("executor", &[volume], &mounts)
        .await
        .unwrap();
    assert_eq!(rebound[0].mount.mount_path, "/mnt/new");
}

#[tokio::test]
async fn cleanup_never_recursively_removes_data_on_a_target() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let manager = manager(directory.path(), fake).await;
    let (volume, mounts) = fixture();
    let published = manager
        .publish("executor", &[volume], &mounts)
        .await
        .unwrap();
    let data = published[0].source().unwrap().join("must-survive");
    fs::write(&data, b"payload").unwrap();
    assert!(manager.unpublish("executor").await.is_err());
    assert_eq!(fs::read(data).unwrap(), b"payload");
}

#[tokio::test]
async fn invalid_identity_access_and_destinations_fail_before_any_rpc() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let manager = manager(directory.path(), fake.clone()).await;
    let (mut volume, mut mounts) = fixture();
    assert!(manager
        .publish("../invalid", std::slice::from_ref(&volume), &mounts)
        .await
        .is_err());
    for path in [
        "/",
        "relative",
        "/mnt/../etc",
        "/mnt/./data",
        "/mnt/",
        "/mnt//data",
    ] {
        mounts.get_mut("workspace").unwrap().mount_path = path.into();
        assert!(manager
            .publish("executor", std::slice::from_ref(&volume), &mounts)
            .await
            .is_err());
    }
    mounts.get_mut("workspace").unwrap().mount_path = "/mnt/workspace".into();
    mounts.get_mut("workspace").unwrap().read_only = false;
    volume.attributes.read_only = true;
    assert!(manager
        .publish("executor", std::slice::from_ref(&volume), &mounts)
        .await
        .is_err());
    volume.attributes.read_only = false;
    volume.state = VolumeState::Failed;
    assert!(manager
        .publish("executor", &[volume], &mounts)
        .await
        .is_err());
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn recovery_rejects_moved_or_corrupt_journals_without_discarding_cleanup_intent() {
    let directory = tempfile::tempdir().unwrap();
    let journal_path = directory.path().join("journals/executor.json");
    let fake = Arc::new(FakeNode {
        journal: journal_path.clone(),
        ..Default::default()
    });
    let manager = manager(directory.path(), fake.clone()).await;
    let (volume, mounts) = fixture();
    manager
        .publish("executor", &[volume], &mounts)
        .await
        .unwrap();
    let saved = fs::read(&journal_path).unwrap();
    let other = directory.path().join("journals/other.json");
    fs::rename(&journal_path, &other).unwrap();
    assert!(VolumeManager::prepare(directory.path(), &HashMap::new())
        .await
        .is_err());
    assert_eq!(fs::read(&other).unwrap(), saved);
    fs::rename(&other, &journal_path).unwrap();
    let mut missing: Journal = serde_json::from_slice(&saved).unwrap();
    missing[0].mount.source = None;
    let invalid = serde_json::to_vec(&missing).unwrap();
    fs::write(&journal_path, &invalid).unwrap();
    assert!(VolumeManager::prepare(directory.path(), &HashMap::new())
        .await
        .is_err());
    assert_eq!(fs::read(&journal_path).unwrap(), invalid);
    let mut entries: Journal = serde_json::from_slice(&saved).unwrap();
    entries[0].mount.source = Some(
        directory
            .path()
            .join("targets/other/workspace")
            .to_string_lossy()
            .into_owned(),
    );
    let invalid = serde_json::to_vec(&entries).unwrap();
    fs::write(&journal_path, &invalid).unwrap();
    assert!(VolumeManager::prepare(directory.path(), &HashMap::new())
        .await
        .is_err());
    assert_eq!(fs::read(&journal_path).unwrap(), invalid);
    let malformed = br#"{"executor_id":"executor","publications":[]}"#;
    fs::write(&journal_path, malformed).unwrap();
    assert!(VolumeManager::prepare(directory.path(), &HashMap::new())
        .await
        .is_err());
    assert_eq!(fs::read(&journal_path).unwrap(), malformed);
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn confirmed_cleanup_journals_do_not_require_runtime_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let first = manager(directory.path(), fake.clone()).await;
    let (volume, mounts) = fixture();
    first.publish("executor", &[volume], &mounts).await.unwrap();
    first.unpublish("executor").await.unwrap();
    let recovered = manager(directory.path(), fake.clone()).await;
    recovered
        .cleanup(|_| async {
            panic!("confirmed cleanup must not destroy a runtime");
        })
        .await
        .unwrap();
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 1);
}

fn executor_session(mounts: HashMap<String, VolumeMount>) -> common::apis::SessionContext {
    common::apis::SessionContext {
        volumes: mounts,
        session_id: "first-session".into(),
        application: common::apis::ApplicationContext {
            name: "test-app".into(),
            shim: common::apis::Shim::Host,
            image: None,
            command: None,
            arguments: Vec::new(),
            working_directory: None,
            environments: HashMap::new(),
            url: None,
            installer: None,
        },
        common_data: None,
        tokens: HashMap::new(),
        batch_size: 1,
    }
}

#[tokio::test]
async fn executor_publications_survive_session_unbind_and_rebind_without_republishing() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let (volume, mounts) = fixture();
    let mut executor = crate::devices::test_executor(Default::default());
    executor.id = "executor".into();
    executor.volume_manager = Some(Arc::new(manager(directory.path(), fake.clone()).await));
    let session = executor_session(mounts);
    executor.session = Some(session.clone());
    executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .unwrap();
    let sources = executor.session.as_ref().unwrap().volumes.clone();
    assert_eq!(
        sources["workspace"].source.as_deref().unwrap(),
        executor.volume_mounts[0]
            .source()
            .unwrap()
            .to_str()
            .unwrap()
    );
    executor.shim_instance = Some(stdng::async_ptr(StoppedRuntime(Arc::new(AtomicBool::new(
        false,
    )))));
    // The local source is runtime metadata, not part of the requested binding.
    executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .unwrap();
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 1);
    executor.session = None;
    assert_eq!(executor.volume_mounts[0].volume, volume);
    assert_eq!(executor.volume_mounts.len(), 1);
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 0);
    let mut next_session = session;
    next_session.session_id = "next-session".into();
    executor.session = Some(next_session);
    executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .unwrap();
    assert_eq!(executor.session.as_ref().unwrap().volumes, sources);
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 1);
    let reported = rpc::flame::v1::Executor::from(&executor);
    assert!(reported.status.unwrap().volumes["workspace"]
        .source
        .is_none());
    let mut shared = crate::devices::test_executor(Default::default());
    shared.update(&executor);
    assert_eq!(shared.volume_mounts, executor.volume_mounts);
    assert!(Arc::ptr_eq(
        shared.volume_manager.as_ref().unwrap(),
        executor.volume_manager.as_ref().unwrap()
    ));
    let shim = executor.shim_instance.take().unwrap();
    stdng::await_ptr!(shim).destroy_instance().await.unwrap();
    executor.unpublish_volumes().await.unwrap();
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 1);
    executor.release().unwrap();
    assert!(executor.volume_mounts.is_empty());
}

#[tokio::test]
async fn executor_replays_ambiguous_publication_before_exposing_sources() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        fail_publish: AtomicBool::new(true),
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let (volume, mounts) = fixture();
    let mut executor = crate::devices::test_executor(Default::default());
    executor.id = "executor".into();
    executor.volume_manager = Some(Arc::new(manager(directory.path(), fake.clone()).await));
    executor.session = Some(executor_session(mounts));

    assert!(executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .is_err());
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 1);
    assert!(executor.volume_mounts.is_empty());
    assert!(executor
        .session
        .as_ref()
        .unwrap()
        .volumes
        .values()
        .all(|mount| mount.source.is_none()));
    let intent: Journal = serde_json::from_slice(&fs::read(&fake.journal).unwrap()).unwrap();
    assert_eq!(intent.len(), 1);
    assert_eq!(intent[0].volume, volume);

    fake.fail_publish.store(false, Ordering::SeqCst);
    executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .unwrap();
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 2);
    assert_eq!(executor.volume_mounts, intent);
    assert_eq!(
        executor.session.as_ref().unwrap().volumes["workspace"]
            .source
            .as_deref()
            .unwrap(),
        intent[0].source().unwrap().to_str().unwrap()
    );
    executor.unpublish_volumes().await.unwrap();
}

#[tokio::test]
async fn executor_cleanup_retries_ambiguous_publication_with_retained_intent() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        fail_publish: AtomicBool::new(true),
        fail_cleanup: AtomicBool::new(true),
        ..Default::default()
    });
    let (volume, mounts) = fixture();
    let mut executor = crate::devices::test_executor(Default::default());
    executor.id = "executor".into();
    executor.volume_manager = Some(Arc::new(manager(directory.path(), fake.clone()).await));
    executor.session = Some(executor_session(mounts));
    assert!(executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .is_err());
    assert!(executor.volume_mounts.is_empty());
    let intent: Journal = serde_json::from_slice(&fs::read(&fake.journal).unwrap()).unwrap();
    assert_eq!(intent.len(), 1);
    assert_eq!(intent[0].volume, volume);
    assert_eq!(intent[0].mount.mount_path, "/mnt/workspace");
    assert!(executor
        .session
        .as_ref()
        .unwrap()
        .volumes
        .values()
        .all(|mount| mount.source.is_none()));
    let mut retry = executor.clone();
    assert!(retry.volume_mounts.is_empty());
    assert!(Arc::ptr_eq(
        retry.volume_manager.as_ref().unwrap(),
        executor.volume_manager.as_ref().unwrap()
    ));
    assert!(retry.unpublish_volumes().await.is_err());
    assert!(retry.volume_manager.is_some());
    fake.fail_cleanup.store(false, Ordering::SeqCst);
    retry.unpublish_volumes().await.unwrap();
    assert!(retry.volume_manager.is_none());
    executor.unpublish_volumes().await.unwrap();
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn executor_publications_reject_changed_bindings_and_volume_identity() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let (volume, mounts) = fixture();
    let mut executor = crate::devices::test_executor(Default::default());
    executor.id = "executor".into();
    executor.volume_manager = Some(Arc::new(manager(directory.path(), fake.clone()).await));
    let original = executor_session(mounts);
    executor.session = Some(original.clone());
    executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .unwrap();
    let held = executor.volume_mounts.clone();
    for changed in 0..4 {
        let mut session = original.clone();
        let mut incoming = volume.clone();
        match changed {
            0 => session.volumes.clear(),
            1 => session.volumes.get_mut("workspace").unwrap().mount_path = "/other".into(),
            2 => session.volumes.get_mut("workspace").unwrap().read_only = false,
            _ => incoming.id = uuid::Uuid::new_v4().to_string(),
        }
        executor.session = Some(session);
        assert!(executor
            .publish_volumes(std::slice::from_ref(&incoming))
            .await
            .is_err());
        assert_eq!(executor.volume_mounts, held);
    }
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 1);
    executor.unpublish_volumes().await.unwrap();
}

#[tokio::test]
async fn retained_volume_free_service_cannot_add_a_volume_binding() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let (volume, mounts) = fixture();
    let mut executor = crate::devices::test_executor(Default::default());
    executor.id = "executor".into();
    executor.volume_manager = Some(Arc::new(manager(directory.path(), fake.clone()).await));
    executor.session = Some(executor_session(HashMap::new()));
    executor.shim_instance = Some(
        crate::shims::new_ptr(&executor, &executor.session.as_ref().unwrap().application).unwrap(),
    );
    executor.session = Some(executor_session(mounts));
    assert!(executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .is_err());
    assert!(executor.volume_mounts.is_empty());
    assert_eq!(fake.publishes.load(Ordering::SeqCst), 0);
}

struct StoppedRuntime(Arc<AtomicBool>);

#[async_trait]
impl crate::shims::Shim for StoppedRuntime {
    async fn create_instance(
        &mut self,
        _: Arc<crate::appmgr::ApplicationManager>,
    ) -> Result<(), FlameError> {
        unreachable!()
    }
    async fn on_session_enter(
        &mut self,
        _: &common::apis::SessionContext,
    ) -> Result<crate::shims::SessionEnterResponse, FlameError> {
        unreachable!()
    }
    async fn on_task_invoke(
        &mut self,
        _: &common::apis::TaskContext,
    ) -> Result<crate::shims::TaskInvokeResponse, FlameError> {
        unreachable!()
    }
    async fn on_session_leave(&mut self) -> Result<(), FlameError> {
        unreachable!()
    }
    async fn destroy_instance(&mut self) -> Result<(), FlameError> {
        self.0.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn releasing_stops_runtime_before_unpublish_and_preserves_failed_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        fail_cleanup: AtomicBool::new(true),
        consumers_stopped: Some(stopped.clone()),
        ..Default::default()
    });
    let (volume, mounts) = fixture();
    let mut executor = crate::devices::test_executor(Default::default());
    executor.id = "executor".into();
    executor.volume_manager = Some(Arc::new(manager(directory.path(), fake.clone()).await));
    executor.session = Some(executor_session(mounts));
    executor
        .publish_volumes(std::slice::from_ref(&volume))
        .await
        .unwrap();
    executor.shim_instance = Some(stdng::async_ptr(StoppedRuntime(stopped.clone())));
    executor.state = common::apis::ExecutorState::Releasing;
    let shared = stdng::new_ptr(executor);
    let snapshot = { stdng::lock_ptr!(shared).unwrap().clone() };
    let mut state = crate::states::from(crate::client::BackendClient::default(), snapshot).unwrap();
    let error = match state.execute().await {
        Ok(_) => panic!("cleanup failure must block unregister"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("busy source target"), "{error}");
    assert!(stopped.load(Ordering::SeqCst));
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 1);
    let journal: Journal = serde_json::from_slice(&fs::read(&fake.journal).unwrap()).unwrap();
    assert_eq!(journal.len(), 1);
    assert!(stdng::lock_ptr!(shared).unwrap().volume_manager.is_some());
}

#[tokio::test]
async fn interrupted_executor_stays_in_inventory_until_volume_cleanup_succeeds() {
    use crate::devices::gpu::GpuManager;
    use crate::devices::DeviceManagers;
    use crate::manager::ExecutorManager;
    use common::apis::{ExecutorState, ResourceRequirement};
    use stdng::{lock_ptr, new_ptr};

    let directory = tempfile::tempdir().unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        fail_cleanup: AtomicBool::new(true),
        consumers_stopped: Some(stopped.clone()),
        ..Default::default()
    });
    let devices = Arc::new(DeviceManagers::with_gpu(
        GpuManager::new()
            .with_workdir(directory.path())
            .with_inventory(vec!["GPU-a".into()])
            .unwrap(),
    ));
    let volume_manager = manager(directory.path(), fake.clone()).await;
    let manager = ExecutorManager::for_test(Default::default(), devices.clone());
    let mut executor = crate::devices::test_executor(ResourceRequirement {
        gpu: 1,
        ..Default::default()
    });
    executor.id = "executor".into();
    executor.assignments = devices.allocate(&executor).unwrap();
    executor.dev_mgr = Some(devices);
    executor.volume_manager = Some(Arc::new(volume_manager));
    let (volume, mounts) = fixture();
    executor.session = Some(executor_session(mounts));
    executor.publish_volumes(&[volume]).await.unwrap();
    executor.shim_instance = Some(stdng::async_ptr(StoppedRuntime(stopped.clone())));
    executor.state = ExecutorState::Bound;
    let shared = new_ptr(executor);
    lock_ptr!(manager.executors)
        .unwrap()
        .insert("executor".into(), shared.clone());

    // Mark the executor before starting its loop to deterministically exercise
    // the interruption path instead of making a backend task RPC.
    manager.interrupt_executors().unwrap();
    crate::executor::start(manager.client.clone(), shared.clone()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fake.unpublishes.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(stopped.load(Ordering::SeqCst));
    manager.reap_interrupted().unwrap();
    assert!(lock_ptr!(manager.executors)
        .unwrap()
        .contains_key("executor"));
    assert_ne!(lock_ptr!(shared).unwrap().state, ExecutorState::Released);
    assert!(fake.journal.exists());
    assert!(directory.path().join("gpu/executor.json").exists());

    fake.fail_cleanup.store(false, Ordering::SeqCst);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while lock_ptr!(shared).unwrap().state != ExecutorState::Released {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    manager.reap_interrupted().unwrap();
    // Local cleanup is sufficient even with an unreachable backend.
    assert!(!lock_ptr!(manager.executors)
        .unwrap()
        .contains_key("executor"));
    assert!(!fake.journal.exists());
    assert!(!directory.path().join("gpu/executor.json").exists());
    assert!(fake.unpublishes.load(Ordering::SeqCst) >= 2);
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_preserves_publications_until_consumer_cleanup_succeeds() {
    use crate::cgroup::CgroupRoot;
    use common::apis::{Volume, VolumeAttributes, VolumeMount, VolumeState};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecoveryNode {
        group: PathBuf,
        unpublishes: AtomicUsize,
    }

    #[async_trait]
    impl Node for RecoveryNode {
        async fn publish(&self, _: &Volume, target: &Path, _: bool) -> Result<(), FlameError> {
            fs::create_dir_all(target)?;
            Ok(())
        }

        async fn unpublish(&self, _: &Volume, _: &Path) -> Result<(), FlameError> {
            assert!(!self.group.try_exists().unwrap());
            self.unpublishes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let cgroup_root = directory.path().join("cgroups");
    fs::create_dir(&cgroup_root).unwrap();
    let base = cgroup_root.join("flame");
    fs::create_dir(&base).unwrap();
    let group = base.join("executor-1");
    // Best-effort stale cleanup skips an entry it cannot inspect.
    // Strict publication recovery must refuse to unpublish it.
    std::os::unix::fs::symlink(&group, &group).unwrap();
    let node = Arc::new(RecoveryNode {
        group: group.clone(),
        unpublishes: AtomicUsize::new(0),
    });
    let root = directory.path().join("volumes");
    let endpoints = HashMap::from([("nfs".into(), "unix:///unused/csi.sock".into())]);
    let volumes = VolumeManager::prepare(&root, &endpoints)
        .await
        .unwrap()
        .with_node("unix:///unused/csi.sock", node.clone())
        .unwrap();
    let mut volume = Volume::new(VolumeAttributes {
        name: "data".into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    });
    volume.state = VolumeState::Ready;
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some("backend-handle".into());
    let publications = volumes
        .publish(
            "executor-1",
            &[volume],
            &HashMap::from([(
                "data".into(),
                VolumeMount {
                    source: None,
                    mount_path: "/workspace/data".into(),
                    read_only: false,
                },
            )]),
        )
        .await
        .unwrap();
    let journal = root.join("journals/executor-1.json");
    let saved = fs::read(&journal).unwrap();
    let cgroups = CgroupRoot::new(cgroup_root);
    let stop_consumers = |id: String| {
        let cgroups = &cgroups;
        async move { cgroups.remove(&id).await }
    };

    assert!(cgroups.cleanup(&HashSet::new()).await.unwrap().is_empty());
    assert!(volumes.cleanup(&stop_consumers).await.is_err());
    assert_eq!(node.unpublishes.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read(&journal).unwrap(), saved);
    assert!(publications[0].source().unwrap().exists());

    // Restart still sees the intent, and can retry once the group is gone.
    fs::remove_file(&group).unwrap();
    let volumes = VolumeManager::prepare(&root, &endpoints)
        .await
        .unwrap()
        .with_node("unix:///unused/csi.sock", node.clone())
        .unwrap();
    volumes.cleanup(&stop_consumers).await.unwrap();
    assert_eq!(node.unpublishes.load(Ordering::SeqCst), 1);
    assert!(!journal.try_exists().unwrap());
    assert!(!publications[0].source().unwrap().exists());
}

#[tokio::test]
async fn executor_open_loads_only_its_own_journal() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let first = manager(directory.path(), fake.clone()).await;
    let (volume, mounts) = fixture();
    first.publish("executor", &[volume], &mounts).await.unwrap();
    let unrelated = directory.path().join("journals/unrelated.json");
    fs::write(&unrelated, b"unrelated invalid journal").unwrap();

    let reopened = VolumeManager::open(directory.path(), &HashMap::new())
        .await
        .unwrap()
        .with_node("unix:///unused/node.sock", fake.clone())
        .unwrap();
    reopened.unpublish("executor").await.unwrap();
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 1);
    assert!(!fake.journal.try_exists().unwrap());
    assert_eq!(fs::read(unrelated).unwrap(), b"unrelated invalid journal");
}

#[tokio::test]
async fn interrupted_final_removal_is_retried_without_unpublishing_again() {
    let directory = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeNode {
        journal: directory.path().join("journals/executor.json"),
        ..Default::default()
    });
    let first = manager(directory.path(), fake.clone()).await;
    let (volume, mounts) = fixture();
    first.publish("executor", &[volume], &mounts).await.unwrap();
    let parent = directory.path().join("targets/executor");
    let blocker = parent.join("keep");
    fs::write(&blocker, b"must not be deleted recursively").unwrap();

    assert!(first.unpublish("executor").await.is_err());
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read(&fake.journal).unwrap(), b"[]");
    assert!(blocker.exists());

    fs::remove_file(blocker).unwrap();
    let recovered = manager(directory.path(), fake.clone()).await;
    recovered
        .cleanup(|_| async { panic!("empty journals have no remaining consumers") })
        .await
        .unwrap();
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 1);
    assert!(!parent.try_exists().unwrap());
    assert!(!fake.journal.try_exists().unwrap());
}
