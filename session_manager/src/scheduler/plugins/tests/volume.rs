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
use crate::model::{NodeInfo, VolumeInfo};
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
        let session = session(&["data"]);
        snapshot.add_session(session.clone()).unwrap();
        if let Some(state) = state {
            snapshot
                .add_volume(Arc::new(VolumeInfo {
                    id: "id".into(),
                    name: "data".into(),
                    state,
                }))
                .unwrap();
        }
        let mut plugin = VolumePlugin::new_ptr();
        plugin.setup(&snapshot).unwrap();
        let expected = state == Some(VolumeState::Ready);
        assert_eq!(
            plugin.is_allocatable(&Arc::new(NodeInfo::default()), &session),
            Some(expected)
        );
        assert_eq!(
            plugin.is_available(&Arc::new(ExecutorInfo::default()), &session),
            Some(expected)
        );
    }
}

#[test]
fn all_references_must_be_ready_and_setup_refreshes_the_snapshot_view() {
    let snapshot = SnapShot::new();
    let session = session(&["data", "output"]);
    snapshot.add_session(session.clone()).unwrap();
    snapshot
        .add_volume(Arc::new(VolumeInfo {
            id: "data-id".into(),
            name: "data".into(),
            state: VolumeState::Ready,
        }))
        .unwrap();
    let mut plugin = VolumePlugin::new_ptr();
    plugin.setup(&snapshot).unwrap();
    let node = Arc::new(NodeInfo::default());
    assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
    snapshot
        .add_volume(Arc::new(VolumeInfo {
            id: "output-id".into(),
            name: "output".into(),
            state: VolumeState::Ready,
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
        .is_available(&Arc::new(ExecutorInfo::default()), &session)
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
