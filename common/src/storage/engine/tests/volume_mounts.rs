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
use crate::apis::{Executor, Node, SessionAttributes, VolumeMount};
use std::collections::HashMap;

fn mounts(name: &str) -> HashMap<String, VolumeMount> {
    HashMap::from([(
        name.into(),
        VolumeMount {
            source: None,
            mount_path: "/CaseSensitive/Workspace".into(),
            read_only: true,
        },
    )])
}

fn duplicate_mounts() -> HashMap<String, VolumeMount> {
    let mut values = mounts("WorkSpace");
    values.extend(mounts("workspace"));
    values
}

#[tokio::test]
async fn executor_version_overflow_and_delete_are_handled_by_engine() {
    let directory = tempfile::tempdir().unwrap();
    let filesystem = format!("fs://{}", directory.path().display());
    for recoverable in [false, true] {
        let filesystem = format!("{}/{}", filesystem, recoverable);
        let url = filesystem.as_str();
        let engine = connect(url).await.unwrap();
        engine
            .create_node(&Node {
                name: "node".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let executor = Executor {
            id: "executor".into(),
            node: "node".into(),
            version: u64::MAX,
            ..Default::default()
        };
        engine.create_executor(&executor).await.unwrap();
        assert!(matches!(
            engine.update_executor(&executor).await,
            Err(FlameError::InvalidState(_))
        ));
        if recoverable {
            assert_eq!(
                engine
                    .get_executor(&executor.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .version,
                u64::MAX
            );
            assert!(matches!(
                engine
                    .update_executor_state(&executor.id, crate::apis::ExecutorState::Idle)
                    .await,
                Err(FlameError::InvalidState(_))
            ));
        }
        engine.delete_executor(&executor.id).await.unwrap();
        assert!(matches!(
            engine.update_executor(&executor).await,
            Err(FlameError::NotFound(_))
        ));
    }
}

fn session(volumes: HashMap<String, VolumeMount>) -> SessionAttributes {
    SessionAttributes {
        id: "SessionCase".into(),
        application: "ApplicationCase".into(),
        volumes,
        ..Default::default()
    }
}

#[tokio::test]
async fn session_mount_keys_normalize_before_storage_and_spec_comparison() {
    let directory = tempfile::tempdir().unwrap();
    let filesystem = format!("fs://{}", directory.path().display());
    for recoverable in [false, true] {
        let filesystem = format!("{}/{}", filesystem, recoverable);
        let url = filesystem.as_str();
        let engine = connect(url).await.unwrap();
        let created = engine
            .create_session(SessionAttributes {
                recoverable,
                ..session(mounts("WorkSpace"))
            })
            .await
            .unwrap();
        assert_eq!(created.id, "SessionCase");
        assert_eq!(created.application, "ApplicationCase");
        assert_eq!(created.volumes, mounts("workspace"));
        assert_eq!(
            engine
                .get_session("SessionCase".into())
                .await
                .unwrap()
                .volumes,
            created.volumes
        );
        let reopened = engine
            .open_session(
                "SessionCase".into(),
                Some(SessionAttributes {
                    recoverable,
                    ..session(mounts("WORKSPACE"))
                }),
            )
            .await
            .unwrap();
        assert_eq!(reopened.volumes, created.volumes);
        assert!(matches!(
            engine
                .open_session("SessionCase".into(), Some(session(duplicate_mounts())))
                .await,
            Err(FlameError::InvalidConfig(_))
        ));
        let mut changed = mounts("workspace");
        changed.get_mut("workspace").unwrap().read_only = false;
        assert!(matches!(
            engine
                .open_session(
                    "SessionCase".into(),
                    Some(SessionAttributes {
                        recoverable,
                        ..session(changed)
                    })
                )
                .await,
            Err(FlameError::InvalidConfig(_))
        ));
        let mut rejected = session(duplicate_mounts());
        rejected.id = "RejectedSession".into();
        assert!(matches!(
            engine.create_session(rejected).await,
            Err(FlameError::InvalidConfig(_))
        ));
        assert!(matches!(
            engine.get_session("RejectedSession".into()).await,
            Err(FlameError::NotFound(_))
        ));
        if recoverable {
            let metadata: serde_json::Value = serde_json::from_slice(
                &std::fs::read(
                    directory
                        .path()
                        .join(recoverable.to_string())
                        .join("sessions/SessionCase/metadata"),
                )
                .unwrap(),
            )
            .unwrap();
            assert!(metadata["volumes"].get("workspace").is_some());
            assert!(metadata["volumes"].get("WorkSpace").is_none());
            let restarted = connect(url).await.unwrap();
            assert_eq!(
                restarted
                    .get_session("SessionCase".into())
                    .await
                    .unwrap()
                    .volumes,
                mounts("workspace")
            );
        }
    }
}

#[tokio::test]
async fn executor_mount_keys_normalize_before_create_update_and_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let filesystem = format!("fs://{}", directory.path().display());
    for recoverable in [false, true] {
        let filesystem = format!("{}/{}", filesystem, recoverable);
        let url = filesystem.as_str();
        let engine = connect(url).await.unwrap();
        engine
            .create_node(&Node {
                name: "NodeCase".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let requested = Executor {
            id: "ExecutorCase".into(),
            node: "NodeCase".into(),
            volumes: mounts("WorkSpace"),
            ..Default::default()
        };
        let created = engine.create_executor(&requested).await.unwrap();
        assert_eq!(created.id, requested.id);
        assert_eq!(created.node, requested.node);
        assert_eq!(created.volumes, mounts("workspace"));
        let mut changing = created.clone();
        changing.volumes = mounts("WORKSPACE");
        let updated = engine.update_executor(&changing).await.unwrap();
        assert_eq!(updated.volumes, created.volumes);
        assert_eq!(updated.version, created.version + 1);
        // A stale input cannot reuse a revision assigned by the engine.
        let next = engine.update_executor(&changing).await.unwrap();
        assert_eq!(next.version, updated.version + 1);
        changing.volumes = duplicate_mounts();
        assert!(matches!(
            engine.update_executor(&changing).await,
            Err(FlameError::InvalidConfig(_))
        ));
        changing.id = "RejectedExecutor".into();
        assert!(matches!(
            engine.create_executor(&changing).await,
            Err(FlameError::InvalidConfig(_))
        ));
        if recoverable {
            let metadata: serde_json::Value = serde_json::from_slice(
                &std::fs::read(
                    directory
                        .path()
                        .join(recoverable.to_string())
                        .join("nodes/NodeCase/executors/ExecutorCase/metadata"),
                )
                .unwrap(),
            )
            .unwrap();
            assert!(metadata["volumes"].get("workspace").is_some());
            assert!(metadata["volumes"].get("WORKSPACE").is_none());
            let restarted = connect(url).await.unwrap();
            assert_eq!(
                restarted
                    .get_executor(&requested.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .volumes,
                mounts("workspace")
            );
            assert!(restarted
                .get_executor(&"RejectedExecutor".into())
                .await
                .unwrap()
                .is_none());
        }
    }
}

#[tokio::test]
async fn recovery_normalizes_map_keys_and_rejects_duplicate_aliases() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", directory.path().display());
    let engine = connect(&url).await.unwrap();
    engine
        .create_session(session(mounts("workspace")))
        .await
        .unwrap();
    engine
        .create_node(&Node {
            name: "NodeCase".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let executor = Executor {
        id: "ExecutorCase".into(),
        node: "NodeCase".into(),
        volumes: mounts("workspace"),
        ..Default::default()
    };
    engine.create_executor(&executor).await.unwrap();
    let paths = [
        directory.path().join("sessions/SessionCase/metadata"),
        directory
            .path()
            .join("nodes/NodeCase/executors/ExecutorCase/metadata"),
    ];
    for path in &paths {
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mount = metadata["volumes"]
            .as_object_mut()
            .unwrap()
            .remove("workspace")
            .unwrap();
        metadata["volumes"]["WorkSpace"] = mount;
        std::fs::write(path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    }
    let restored = connect(&url).await.unwrap();
    assert_eq!(
        restored
            .get_session("SessionCase".into())
            .await
            .unwrap()
            .volumes,
        mounts("workspace")
    );
    assert_eq!(
        restored
            .get_executor(&executor.id)
            .await
            .unwrap()
            .unwrap()
            .volumes,
        mounts("workspace")
    );
    for path in &paths {
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        metadata["volumes"]["workspace"] = metadata["volumes"]["WorkSpace"].clone();
        std::fs::write(path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    }
    let rejected = connect(&url).await.unwrap();
    assert!(rejected.get_session("SessionCase".into()).await.is_err());
    assert!(rejected.get_executor(&executor.id).await.unwrap().is_none());
}
