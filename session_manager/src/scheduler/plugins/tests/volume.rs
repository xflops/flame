/*
Copyright 2025 The Flame Authors.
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
use crate::model::{AppInfo, NodeInfo, VolumeInfo};
use crate::scheduler::plugins::volume::VolumePlugin;
use common::apis::{SessionState, VolumeMount, VolumeState};

fn session(names: &[&str]) -> SessionInfoPtr {
    Arc::new(SessionInfo {
        id: "session".into(),
        application: "app".into(),
        state: SessionState::Open,
        volumes: names
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    VolumeMount {
                        mount_path: format!("/{name}"),
                        read_only: false,
                    },
                )
            })
            .collect(),
        ..Default::default()
    })
}

#[test]
fn missing_or_nonready_volumes_block_both_allocation_and_binding() {
    for state in [
        None,
        Some(VolumeState::Provisioning),
        Some(VolumeState::Ready),
        Some(VolumeState::Deleting),
        Some(VolumeState::Failed),
    ] {
        let snapshot = SnapShot::new();
        snapshot
            .add_application(Arc::new(AppInfo {
                name: "app".into(),
                shim: Shim::Host,
                ..Default::default()
            }))
            .unwrap();
        let session = session(&["data"]);
        snapshot.add_session(session.clone()).unwrap();
        snapshot
            .add_node(Arc::new(NodeInfo {
                name: "worker".into(),
                os: "linux".into(),
                volume_drivers: HashMap::from([("nfs".into(), "nfs.csi.k8s.io".into())]),
                shims: vec![Shim::Host],
                ..Default::default()
            }))
            .unwrap();
        if let Some(state) = state {
            snapshot
                .add_volume(Arc::new(VolumeInfo {
                    id: "id".into(),
                    name: "data".into(),
                    state,
                    backend_ready: true,
                    read_only: false,
                    driver: "nfs".into(),
                    driver_name: Some("nfs.csi.k8s.io".into()),
                }))
                .unwrap();
        }
        let mut plugin = VolumePlugin::new_ptr();
        plugin.setup(&snapshot).unwrap();
        let expected = state == Some(VolumeState::Ready);
        assert_eq!(
            plugin.is_allocatable(
                &Arc::new(NodeInfo {
                    name: "worker".into(),
                    os: "linux".into(),
                    volume_drivers: HashMap::from([("nfs".into(), "nfs.csi.k8s.io".into())]),
                    shims: vec![Shim::Host],
                    ..Default::default()
                }),
                &session
            ),
            Some(expected)
        );
        assert_eq!(
            plugin.is_available(
                &Arc::new(ExecutorInfo {
                    node: "worker".into(),
                    ..Default::default()
                }),
                &session
            ),
            Some(expected)
        );
    }
}

#[test]
fn all_references_must_be_ready_and_setup_refreshes_the_snapshot_view() {
    let snapshot = SnapShot::new();
    snapshot
        .add_application(Arc::new(AppInfo {
            name: "app".into(),
            shim: Shim::Host,
            ..Default::default()
        }))
        .unwrap();
    let session = session(&["data", "output"]);
    snapshot.add_session(session.clone()).unwrap();
    snapshot
        .add_volume(Arc::new(VolumeInfo {
            id: "data-id".into(),
            name: "data".into(),
            state: VolumeState::Ready,
            backend_ready: true,
            read_only: false,
            driver: "nfs".into(),
            driver_name: Some("nfs.csi.k8s.io".into()),
        }))
        .unwrap();
    let mut plugin = VolumePlugin::new_ptr();
    plugin.setup(&snapshot).unwrap();
    let node = Arc::new(NodeInfo {
        name: "worker".into(),
        os: "linux".into(),
        volume_drivers: HashMap::from([("nfs".into(), "nfs.csi.k8s.io".into())]),
        shims: vec![Shim::Host],
        ..Default::default()
    });
    assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
    snapshot
        .add_volume(Arc::new(VolumeInfo {
            id: "output-id".into(),
            name: "output".into(),
            state: VolumeState::Ready,
            backend_ready: true,
            read_only: false,
            driver: "nfs".into(),
            driver_name: Some("nfs.csi.k8s.io".into()),
        }))
        .unwrap();
    // A scheduling cycle uses its setup view until the next setup.
    assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
    plugin.setup(&snapshot).unwrap();
    assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
}

#[test]
fn volume_free_sessions_remain_eligible_and_the_plugin_is_always_enabled() {
    let snapshot = SnapShot::new();
    let session = session(&[]);
    snapshot.add_session(session.clone()).unwrap();
    let manager = PluginManager::setup(
        &snapshot,
        &PluginsOptions {
            policies: vec![],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(lock_ptr!(manager.plugins)
        .unwrap()
        .iter()
        .any(|(name, _)| name == "volume"));
    assert!(manager
        .is_available(
            &Arc::new(ExecutorInfo {
                node: "worker".into(),
                ..Default::default()
            }),
            &session
        )
        .unwrap());
    assert!(manager
        .is_allocatable(
            &Arc::new(NodeInfo {
                shims: vec![Shim::Host],
                ..Default::default()
            }),
            &session
        )
        .unwrap());
}

#[test]
fn mount_placement_checks_runtime_identity_read_only_and_backend_metadata() {
    let snapshot = SnapShot::new();
    snapshot
        .add_application(Arc::new(AppInfo {
            name: "app".into(),
            shim: Shim::Host,
            ..Default::default()
        }))
        .unwrap();
    let session = session(&["data"]);
    snapshot.add_session(session.clone()).unwrap();
    let node = Arc::new(NodeInfo {
        name: "worker".into(),
        os: "linux".into(),
        shims: vec![Shim::Host],
        volume_drivers: HashMap::from([("nfs".into(), "driver".into())]),
        ..Default::default()
    });
    snapshot.add_node(node.clone()).unwrap();
    for (identity, backend_ready, read_only, expected) in [
        ("driver", true, false, true),
        ("wrong-driver", true, false, false),
        ("driver", false, false, false),
        ("driver", true, true, false),
    ] {
        snapshot
            .add_volume(Arc::new(VolumeInfo {
                id: "id".into(),
                name: "data".into(),
                state: VolumeState::Ready,
                backend_ready,
                read_only,
                driver: "nfs".into(),
                driver_name: Some(identity.into()),
            }))
            .unwrap();
        let mut plugin = VolumePlugin::new_ptr();
        plugin.setup(&snapshot).unwrap();
        assert_eq!(plugin.is_allocatable(&node, &session), Some(expected));
        assert_eq!(
            plugin.is_available(
                &Arc::new(ExecutorInfo {
                    node: "worker".into(),
                    shim: Shim::Wasm,
                    ..Default::default()
                }),
                &session
            ),
            Some(false)
        );
        let mut unsupported = (*node).clone();
        unsupported.os = "darwin".into();
        assert_eq!(
            plugin.is_allocatable(&Arc::new(unsupported), &session),
            Some(false)
        );
    }
}

#[test]
fn runtime_and_os_gate_volume_sessions_but_preserve_volume_free_sessions() {
    for shim in [Shim::Host, Shim::Cri, Shim::Wasm] {
        for os in ["linux", "darwin", "windows", ""] {
            let snapshot = SnapShot::new();
            snapshot
                .add_application(Arc::new(AppInfo {
                    name: "app".into(),
                    shim,
                    ..Default::default()
                }))
                .unwrap();
            snapshot
                .add_volume(Arc::new(VolumeInfo {
                    id: "data-id".into(),
                    name: "data".into(),
                    state: VolumeState::Ready,
                    backend_ready: true,
                    read_only: false,
                    driver: "nfs".into(),
                    driver_name: Some("driver".into()),
                }))
                .unwrap();
            let node = Arc::new(NodeInfo {
                name: "worker".into(),
                os: os.into(),
                shims: vec![shim],
                volume_drivers: HashMap::from([("nfs".into(), "driver".into())]),
                ..Default::default()
            });
            snapshot.add_node(node.clone()).unwrap();
            let executor = Arc::new(ExecutorInfo {
                node: "worker".into(),
                shim,
                ..Default::default()
            });
            for names in [vec!["data"], vec![]] {
                let session = session(&names);
                snapshot.add_session(session.clone()).unwrap();
                let mut plugin = VolumePlugin::new_ptr();
                plugin.setup(&snapshot).unwrap();
                let eligible =
                    names.is_empty() || (os == "linux" && matches!(shim, Shim::Host | Shim::Cri));
                assert_eq!(
                    plugin.is_allocatable(&node, &session),
                    Some(eligible),
                    "{shim:?}, {os:?}, {names:?}"
                );
                let executor = Arc::new(ExecutorInfo {
                    volumes: if shim == Shim::Cri {
                        session.volumes.clone()
                    } else {
                        HashMap::new()
                    },
                    ..executor.as_ref().clone()
                });
                assert_eq!(
                    plugin.is_available(&executor, &session),
                    Some(eligible),
                    "{shim:?}, {os:?}, {names:?}"
                );
            }
        }
    }
}

#[test]
fn cri_reuse_requires_the_container_creation_mount_map() {
    let snapshot = SnapShot::new();
    snapshot
        .add_application(Arc::new(AppInfo {
            name: "app".into(),
            shim: Shim::Cri,
            ..Default::default()
        }))
        .unwrap();
    let session = session(&["data"]);
    snapshot.add_session(session.clone()).unwrap();
    snapshot
        .add_volume(Arc::new(VolumeInfo {
            id: "data-id".into(),
            name: "data".into(),
            state: VolumeState::Ready,
            backend_ready: true,
            read_only: false,
            driver: "nfs".into(),
            driver_name: Some("driver".into()),
        }))
        .unwrap();
    let node = Arc::new(NodeInfo {
        name: "worker".into(),
        os: "linux".into(),
        shims: vec![Shim::Cri],
        volume_drivers: HashMap::from([("nfs".into(), "driver".into())]),
        ..Default::default()
    });
    snapshot.add_node(node.clone()).unwrap();
    let mut plugin = VolumePlugin::new_ptr();
    plugin.setup(&snapshot).unwrap();
    assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
    for (path, read_only, expected) in [
        ("/data", false, true),
        ("/other", false, false),
        ("/data", true, false),
    ] {
        let executor = Arc::new(ExecutorInfo {
            node: "worker".into(),
            shim: Shim::Cri,
            volumes: HashMap::from([(
                "data".into(),
                VolumeMount {
                    mount_path: path.into(),
                    read_only,
                },
            )]),
            ..Default::default()
        });
        assert_eq!(plugin.is_available(&executor, &session), Some(expected));
    }
    let empty_container = Arc::new(ExecutorInfo {
        node: "worker".into(),
        shim: Shim::Cri,
        ..Default::default()
    });
    assert_eq!(plugin.is_available(&empty_container, &session), Some(false));
    let empty_session = super::volume::session(&[]);
    snapshot.add_session(empty_session.clone()).unwrap();
    plugin.setup(&snapshot).unwrap();
    let mounted_container = Arc::new(ExecutorInfo {
        volumes: session.volumes.clone(),
        ..empty_container.as_ref().clone()
    });
    assert_eq!(
        plugin.is_available(&mounted_container, &empty_session),
        Some(false)
    );
    assert_eq!(
        plugin.is_available(&empty_container, &empty_session),
        Some(true)
    );
}

#[test]
fn pending_host_volume_ownership_must_match_the_next_binding() {
    let snapshot = SnapShot::new();
    snapshot
        .add_application(Arc::new(AppInfo {
            name: "app".into(),
            shim: Shim::Host,
            ..Default::default()
        }))
        .unwrap();
    let requested = session(&["data"]);
    snapshot.add_session(requested.clone()).unwrap();
    snapshot
        .add_volume(Arc::new(VolumeInfo {
            id: "data-id".into(),
            name: "data".into(),
            state: VolumeState::Ready,
            backend_ready: true,
            read_only: false,
            driver: "nfs".into(),
            driver_name: Some("driver".into()),
        }))
        .unwrap();
    snapshot
        .add_node(Arc::new(NodeInfo {
            name: "worker".into(),
            os: "linux".into(),
            shims: vec![Shim::Host],
            volume_drivers: HashMap::from([("nfs".into(), "driver".into())]),
            ..Default::default()
        }))
        .unwrap();
    let mut plugin = VolumePlugin::new_ptr();
    plugin.setup(&snapshot).unwrap();
    let mut executor = ExecutorInfo {
        node: "worker".into(),
        shim: Shim::Host,
        ..Default::default()
    };
    assert_eq!(
        plugin.is_available(&Arc::new(executor.clone()), &requested),
        Some(true)
    );
    executor.volumes = requested.volumes.clone();
    assert_eq!(
        plugin.is_available(&Arc::new(executor.clone()), &requested),
        Some(true)
    );
    executor.volumes.get_mut("data").unwrap().mount_path = "/other".into();
    assert_eq!(
        plugin.is_available(&Arc::new(executor), &requested),
        Some(false)
    );
}
