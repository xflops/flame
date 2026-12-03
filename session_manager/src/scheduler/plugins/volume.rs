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

use common::apis::{SessionID, VolumeState};
use common::FlameError;

use crate::model::{ExecutorInfoPtr, NodeInfoPtr, SessionInfoPtr, SnapShot};
use crate::scheduler::plugins::{Plugin, PluginPtr};

pub struct VolumePlugin {
    ready_volumes: HashMap<SessionID, bool>,
}

impl VolumePlugin {
    pub fn new_ptr() -> PluginPtr {
        Box::new(Self {
            ready_volumes: HashMap::new(),
        })
    }
}

impl Plugin for VolumePlugin {
    fn name(&self) -> &'static str {
        "volume"
    }

    fn setup(&mut self, snapshot: &SnapShot) -> Result<(), FlameError> {
        self.ready_volumes.clear();
        for session in snapshot.find_sessions(None)?.values() {
            let mut ready = true;
            for name in session.volumes.keys() {
                if !snapshot
                    .get_volume(name)?
                    .is_some_and(|volume| volume.state == VolumeState::Ready)
                {
                    ready = false;
                    break;
                }
            }
            self.ready_volumes.insert(session.id.clone(), ready);
        }
        Ok(())
    }

    fn is_available(&self, _: &ExecutorInfoPtr, session: &SessionInfoPtr) -> Option<bool> {
        self.ready_volumes.get(&session.id).copied()
    }

    fn is_allocatable(&self, _: &NodeInfoPtr, session: &SessionInfoPtr) -> Option<bool> {
        self.ready_volumes.get(&session.id).copied()
    }
}
