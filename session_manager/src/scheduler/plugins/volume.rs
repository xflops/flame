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

//! Volume readiness is evaluated from the scheduling snapshot, without I/O.

use std::collections::HashMap;

use common::apis::{SessionID, Shim, VolumeState, OS_LINUX};
use common::FlameError;

use crate::model::{ExecutorInfoPtr, NodeInfoPtr, SessionInfoPtr, SnapShot};
use crate::scheduler::plugins::{Plugin, PluginPtr};

pub struct VolumePlugin {
    ready_volumes: HashMap<SessionID, bool>,
    drivers: HashMap<SessionID, Vec<(String, String)>>,
    nodes: HashMap<String, NodeInfoPtr>,
}

impl VolumePlugin {
    pub fn new_ptr() -> PluginPtr {
        Box::new(Self {
            ready_volumes: HashMap::new(),
            drivers: HashMap::new(),
            nodes: HashMap::new(),
        })
    }
}

impl VolumePlugin {
    fn supports(&self, node: &NodeInfoPtr, session: &SessionID) -> bool {
        node.os == OS_LINUX
            && self.drivers.get(session).is_some_and(|required| {
                required
                    .iter()
                    .all(|(alias, identity)| node.volume_drivers.get(alias) == Some(identity))
            })
    }
}

impl Plugin for VolumePlugin {
    fn name(&self) -> &'static str {
        "volume"
    }

    fn setup(&mut self, snapshot: &SnapShot) -> Result<(), FlameError> {
        self.ready_volumes.clear();
        self.drivers.clear();
        self.nodes = snapshot.find_nodes(None)?;
        for session in snapshot.find_sessions(None)?.values() {
            let mut ready = session.volumes.is_empty()
                || snapshot
                    .get_application(&session.application)?
                    .is_some_and(|application| matches!(application.shim, Shim::Host | Shim::Cri));
            let mut required = Vec::new();
            for (name, mount) in &session.volumes {
                let Some(volume) = snapshot.get_volume(name)? else {
                    ready = false;
                    break;
                };
                if volume.state != VolumeState::Ready
                    || !volume.backend_ready
                    || (volume.read_only && !mount.read_only)
                {
                    ready = false;
                    break;
                }
                if let Some(identity) = &volume.driver_name {
                    required.push((volume.driver.clone(), identity.clone()));
                }
            }
            self.drivers.insert(session.id.clone(), required);
            self.ready_volumes.insert(session.id.clone(), ready);
        }
        Ok(())
    }

    fn is_available(&self, executor: &ExecutorInfoPtr, session: &SessionInfoPtr) -> Option<bool> {
        self.ready_volumes.get(&session.id).map(|ready| {
            *ready
                && (executor.volumes.is_empty() || executor.volumes == session.volumes)
                && (executor.shim != Shim::Cri || executor.volumes == session.volumes)
                && (session.volumes.is_empty()
                    || (matches!(executor.shim, Shim::Host | Shim::Cri)
                        && self
                            .nodes
                            .get(&executor.node)
                            .is_some_and(|node| self.supports(node, &session.id))))
        })
    }

    fn is_allocatable(&self, node: &NodeInfoPtr, session: &SessionInfoPtr) -> Option<bool> {
        self.ready_volumes.get(&session.id).map(|ready| {
            *ready
                && (session.volumes.is_empty()
                    || (node
                        .shims
                        .iter()
                        .any(|shim| matches!(shim, Shim::Host | Shim::Cri))
                        && self.supports(node, &session.id)))
        })
    }
}
