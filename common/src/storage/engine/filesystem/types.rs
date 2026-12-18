/*
Copyright 2023 The Flame Authors.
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

use super::payload::{self, Part, PayloadFile, PayloadStorage};
use crate::apis::{Executor, Node, SessionState, TaskID, TaskState};
use crate::FlameError;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use stdng::{read_ptr, write_ptr, RWPtr};
use tokio::sync::Mutex;

/// Task metadata stored in tasks.bin with fixed-size records.
///
/// Uses `postcard` with fixed-width (`fixint`) integer fields to ensure constant serialized size.
/// The checksum is calculated using `crc32fast` for data integrity.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub(super) struct TaskMetadata {
    /// Task ID (index in file)
    #[serde(with = "postcard::fixint::le")]
    pub(super) id: u64,
    /// Optimistic locking version
    #[serde(with = "postcard::fixint::le")]
    pub(super) version: u32,
    /// CRC32 checksum of the record (excluding this field)
    #[serde(with = "postcard::fixint::le")]
    pub(super) checksum: u32,
    /// Task state (TaskState enum as u8).
    pub(super) state: u8,
    /// Creation time as Unix epoch milliseconds.
    #[serde(with = "postcard::fixint::le")]
    pub(super) creation_time: i64,
    /// Completion time as Unix epoch milliseconds (0 if not completed).
    #[serde(with = "postcard::fixint::le")]
    pub(super) completion_time: i64,
    /// Offset in inputs.bin where input data starts
    #[serde(with = "postcard::fixint::le")]
    pub(super) input_offset: u64,
    /// Length of input data in bytes
    #[serde(with = "postcard::fixint::le")]
    pub(super) input_len: u64,
    /// Offset in outputs.bin where output data starts
    #[serde(with = "postcard::fixint::le")]
    pub(super) output_offset: u64,
    /// Length of output data in bytes
    #[serde(with = "postcard::fixint::le")]
    pub(super) output_len: u64,
    /// Offset in affinity.bin where the encoded affinity vector starts
    #[serde(with = "postcard::fixint::le")]
    pub(super) affinity_offset: u64,
    /// Length of the encoded affinity vector in bytes
    #[serde(with = "postcard::fixint::le")]
    pub(super) affinity_len: u64,
}

impl TaskMetadata {
    pub(super) fn set_state(&mut self, state: TaskState) {
        self.state = state as u8;
        self.completion_time = if state.is_terminal() {
            Utc::now().timestamp_millis()
        } else {
            0
        };
    }
}

/// Application metadata stored as JSON.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub(super) struct ApplicationMetadata {
    pub(super) name: String,
    pub(super) version: u32,
    pub(super) state: i32,
    pub(super) creation_time: i64,
    #[serde(default)]
    pub(super) shim: i32, // 0 = Host (default), 1 = Wasm, 3 = Cri
    pub(super) image: Option<String>,
    pub(super) description: Option<String>,
    pub(super) labels: Vec<String>,
    pub(super) command: Option<String>,
    pub(super) arguments: Vec<String>,
    pub(super) environments: std::collections::HashMap<String, String>,
    pub(super) working_directory: Option<String>,
    pub(super) max_instances: u32,
    pub(super) delay_release_seconds: i64,
    pub(super) schema: Option<ApplicationSchemaMetadata>,
    pub(super) url: Option<String>,
    #[serde(default)]
    pub(super) installer: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(super) struct ApplicationSchemaMetadata {
    pub(super) input: Option<String>,
    pub(super) output: Option<String>,
    pub(super) common_data: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(super) struct NodeMetadata {
    pub(super) name: String,
    pub(super) state: i32,
    pub(super) capacity_cpu: u64,
    pub(super) capacity_memory: u64,
    #[serde(default)]
    pub(super) capacity_gpu: i32,
    pub(super) allocatable_cpu: u64,
    pub(super) allocatable_memory: u64,
    #[serde(default)]
    pub(super) allocatable_gpu: i32,
    pub(super) info_arch: String,
    pub(super) info_os: String,
    pub(super) creation_time: i64,
    pub(super) last_heartbeat: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(super) struct ExecutorMetadata {
    pub(super) id: String,
    #[serde(default = "legacy_executor_version")]
    pub(super) version: u64,
    pub(super) node: String,
    pub(super) application: String,
    pub(super) resreq_cpu: u64,
    pub(super) resreq_memory: u64,
    #[serde(default)]
    pub(super) resreq_gpu: i32,
    pub(super) shim: i32,
    pub(super) task_id: Option<i64>,
    pub(super) ssn_id: Option<String>,
    pub(super) creation_time: i64,
    pub(super) state: i32,
    #[serde(default)]
    pub(super) volumes: HashMap<String, crate::apis::VolumeMount>,
}

impl NodeMetadata {
    pub(super) fn from_node(node: &Node, creation_time: i64) -> Self {
        Self {
            name: node.name.clone(),
            state: i32::from(node.state),
            capacity_cpu: node.capacity.cpu,
            capacity_memory: node.capacity.memory,
            capacity_gpu: node.capacity.gpu,
            allocatable_cpu: node.allocatable.cpu,
            allocatable_memory: node.allocatable.memory,
            allocatable_gpu: node.allocatable.gpu,
            info_arch: node.info.arch.clone(),
            info_os: node.info.os.clone(),
            creation_time,
            last_heartbeat: Utc::now().timestamp(),
        }
    }
}

impl ExecutorMetadata {
    pub(super) fn from_executor(executor: &Executor) -> Self {
        Self {
            id: executor.id.clone(),
            version: executor.version,
            node: executor.node.clone(),
            application: executor.application.clone(),
            resreq_cpu: executor.resreq.cpu,
            resreq_memory: executor.resreq.memory,
            resreq_gpu: executor.resreq.gpu,
            shim: i32::from(executor.shim),
            task_id: executor.task_id,
            ssn_id: executor.ssn_id.clone(),
            volumes: executor.volumes.clone(),
            creation_time: executor.creation_time.timestamp(),
            state: i32::from(executor.state),
        }
    }
}

fn legacy_executor_version() -> u64 {
    1
}

/// Calculate the fixed record size for TaskMetadata.
pub(super) fn task_record_size() -> usize {
    // Calculate the serialized size of a default TaskMetadata
    let meta = TaskMetadata::default();
    postcard::to_allocvec(&meta)
        .expect("Failed to calculate record size")
        .len()
}

/// Calculate CRC32 checksum for task metadata (excluding the checksum field itself).
pub(super) fn calculate_checksum(meta: &TaskMetadata) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&meta.id.to_le_bytes());
    hasher.update(&meta.version.to_le_bytes());
    hasher.update(&[meta.state]);
    hasher.update(&meta.creation_time.to_le_bytes());
    hasher.update(&meta.completion_time.to_le_bytes());
    hasher.update(&meta.input_offset.to_le_bytes());
    hasher.update(&meta.input_len.to_le_bytes());
    hasher.update(&meta.output_offset.to_le_bytes());
    hasher.update(&meta.output_len.to_le_bytes());
    hasher.finalize()
}

/// Application data and its admission/update gate share one registry entry.
pub(super) struct ApplicationEntry {
    pub(super) metadata: ApplicationMetadata,
}

/// Persisted node metadata coordinated with its executor operations.
pub(super) struct NodeEntry {
    pub(super) metadata: NodeMetadata,
}

pub(super) struct ExecutorEntry {
    pub(super) metadata: ExecutorMetadata,
}

/// Session metadata stored as JSON.
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct SessionMetadata {
    #[serde(default = "default_recoverable")]
    pub(super) recoverable: bool,
    pub(super) id: String,
    pub(super) application: String,
    pub(super) version: u32,
    pub(super) state: i32,
    pub(super) creation_time: i64,
    pub(super) completion_time: Option<i64>,
    pub(super) min_instances: u32,
    pub(super) max_instances: Option<u32>,
    #[serde(default = "default_batch_size")]
    pub(super) batch_size: u32,
    #[serde(default)]
    pub(super) priority: u32,
    #[serde(default = "default_retry_limit")]
    pub(super) retry_limit: u32,
    pub(super) common_data_len: u64,
    #[serde(default)]
    pub(super) tokens: HashMap<String, String>,
    #[serde(default)]
    pub(super) volumes: HashMap<String, crate::apis::VolumeMount>,
    #[serde(default)]
    pub(super) resreq_cpu: Option<u64>,
    #[serde(default)]
    pub(super) resreq_memory: Option<u64>,
    #[serde(default)]
    pub(super) resreq_gpu: Option<i32>,
}

impl Default for SessionMetadata {
    fn default() -> Self {
        Self {
            recoverable: true,
            id: Default::default(),
            application: Default::default(),
            version: Default::default(),
            state: Default::default(),
            creation_time: Default::default(),
            completion_time: Default::default(),
            min_instances: Default::default(),
            max_instances: Default::default(),
            batch_size: Default::default(),
            priority: Default::default(),
            retry_limit: default_retry_limit(),
            common_data_len: Default::default(),
            tokens: Default::default(),
            volumes: Default::default(),
            resreq_cpu: Default::default(),
            resreq_memory: Default::default(),
            resreq_gpu: Default::default(),
        }
    }
}

/// Session metadata and the runtime resources shared by its operations.
pub(super) struct SessionEntry {
    pub(super) metadata: SessionMetadata,
    pub(super) payload: Box<dyn PayloadStorage>,
    pub(super) closed_task_counts: Option<crate::apis::TaskCounts>,
    pub(super) commit: Mutex<()>,
    pub(super) tasks: parking_lot::Mutex<HashMap<TaskID, RWPtr<()>>>,
}

fn default_retry_limit() -> u32 {
    crate::ctx::DEFAULT_SESSION_RETRY_LIMITS
}

fn default_batch_size() -> u32 {
    1
}

impl Default for SessionEntry {
    fn default() -> Self {
        Self::new(SessionMetadata::default(), PathBuf::new())
    }
}

impl SessionEntry {
    pub(super) fn new(metadata: SessionMetadata, dir: PathBuf) -> Self {
        Self {
            payload: payload::connect(dir, metadata.recoverable),
            metadata,
            closed_task_counts: None,
            commit: Mutex::default(),
            tasks: Default::default(),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.metadata.state == SessionState::Closed as i32
    }

    /// The gate of one task, retained while an operation or waiter owns it.
    pub(super) fn task_lock(&self, task_id: TaskID) -> RWPtr<()> {
        self.tasks.lock().entry(task_id).or_default().clone()
    }

    /// Run `f` holding the task's write lock. `f` is always synchronous, so a
    /// lock is never held across an await and a waiter only waits for one
    /// synchronous operation on the same task.
    pub(super) fn with_task<R>(&self, task_id: TaskID, f: impl FnOnce() -> R) -> R {
        let result = {
            let lock = self.task_lock(task_id);
            let _guard = write_ptr!(lock).unwrap();
            f()
        };
        self.prune_task_lock(task_id);
        result
    }

    /// Run `f` holding the task's read lock: no writer is mid-update.
    pub(super) fn with_task_read<R>(&self, task_id: TaskID, f: impl FnOnce() -> R) -> R {
        let result = {
            let lock = self.task_lock(task_id);
            let _guard = read_ptr!(lock).unwrap();
            f()
        };
        self.prune_task_lock(task_id);
        result
    }

    fn prune_task_lock(&self, task_id: TaskID) {
        let mut tasks = self.tasks.lock();
        if tasks
            .get(&task_id)
            .is_some_and(|gate| Arc::strong_count(gate) == 1)
        {
            tasks.remove(&task_id);
        }
    }

    pub(super) fn part(&self, part: Part) -> Result<Arc<PayloadFile>, FlameError> {
        self.payload.part(part, self.is_closed())
    }

    pub(super) fn release_files(&self) {
        self.payload.release(self.is_closed());
    }
}

fn default_recoverable() -> bool {
    true
}
