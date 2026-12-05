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
use common::apis::VolumeAttributes;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct FakeNode {
    publishes: AtomicUsize,
    unpublishes: AtomicUsize,
    fail_publish: AtomicBool,
    fail_cleanup: AtomicBool,
    journal: PathBuf,
}

#[async_trait]
impl Node for FakeNode {
    async fn identity(&self) -> Result<String, FlameError> {
        Ok("nfs.csi.k8s.io".into())
    }
    async fn publish(
        &self,
        volume: &Volume,
        target: &Path,
        read_only: bool,
    ) -> Result<(), FlameError> {
        let persisted: Journal = serde_json::from_slice(&fs::read(&self.journal).unwrap()).unwrap();
        assert!(
            persisted.iter().any(|entry| entry.volume == *volume
                && entry.target == target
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
                mount_path: "/mnt/workspace".into(),
                read_only: true,
            },
        )]
        .into(),
    )
}

async fn manager(path: &Path, node: Arc<FakeNode>) -> VolumeManager {
    let mut manager = VolumeManager::prepare(
        path,
        &[("nfs".into(), "unix:///unused/node.sock".into())].into(),
    )
    .await
    .unwrap();
    manager.test_node = Some(node);
    manager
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
    assert_eq!(second.pending_executors().unwrap(), vec!["executor"]);
    assert_eq!(
        fake.unpublishes.load(Ordering::SeqCst),
        0,
        "loading journal must not detach live namespaces"
    );
    fake.fail_cleanup.store(true, Ordering::SeqCst);
    assert!(second.cleanup("executor").await.is_err());
    let saved: Journal = serde_json::from_slice(&fs::read(&fake.journal).unwrap()).unwrap();
    assert_eq!(saved.len(), 1);
    fake.fail_cleanup.store(false, Ordering::SeqCst);
    second.cleanup("executor").await.unwrap();
    let saved: Journal = serde_json::from_slice(&fs::read(&fake.journal).unwrap()).unwrap();
    assert!(saved.is_empty());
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
    manager.cleanup("executor").await.unwrap();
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
    let data = published[0].target.join("must-survive");
    fs::write(&data, b"payload").unwrap();
    assert!(manager.cleanup("executor").await.is_err());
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
    let mut entries: Journal = serde_json::from_slice(&saved).unwrap();
    entries[0].target = directory.path().join("targets/other/workspace");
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
    first.cleanup("executor").await.unwrap();
    let recovered = manager(directory.path(), fake.clone()).await;
    assert!(recovered.pending_executors().unwrap().is_empty());
    assert_eq!(fake.unpublishes.load(Ordering::SeqCst), 1);
}
