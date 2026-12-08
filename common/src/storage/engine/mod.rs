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

use std::sync::Arc;

use crate::apis::{
    Application, ApplicationAttributes, ApplicationID, ApplicationState, ExecutorID, ExecutorState,
    Node, Session, SessionAttributes, SessionID, SessionState, Task, TaskGID, TaskInput,
    TaskOptions, TaskResult, TaskState,
};
use crate::apis::{ApplicationFilter, Executor, Page, TaskFilter, Volume, VolumeFilter};
use crate::FlameError;

mod filesystem;
pub(super) mod none;

#[cfg(test)]
mod tests;

pub type EnginePtr = Arc<dyn Engine>;

pub trait Engine: Send + Sync + 'static {
    /// Retire a session from the live namespace.
    fn stale_session(&self, id: SessionID) -> Result<(), FlameError>;

    // Volume metadata only; filesystem is durable, none is memory-only.
    // Public provisioning/deletion is Phase 2.
    fn create_volume(&self, record: &Volume) -> Result<Volume, FlameError>;
    fn get_volume(&self, name: &str) -> Result<Option<Volume>, FlameError>;
    /// Return volume metadata without events, ordered by canonical name ascending, filtering
    /// before paging. `None` returns every volume without paging. Exact name
    /// selectors are normalized and validated; an empty list matches none,
    /// and duplicate names or case aliases do not duplicate records.
    /// The page total counts all matches before paging, including for an empty
    /// or out-of-range page. Both memory-only and filesystem engines share this
    /// contract.
    fn find_volume_metadata(
        &self,
        filter: Option<&VolumeFilter>,
    ) -> Result<Page<Volume>, FlameError>;

    fn update_volume(&self, record: &Volume) -> Result<Volume, FlameError>;
    /// Delete only the volume with this resource UUID. An absent UUID is a no-op.
    fn delete_volume(&self, id: &str) -> Result<(), FlameError>;

    // Application operations
    fn register_application(
        &self,
        name: String,
        attr: ApplicationAttributes,
    ) -> Result<Application, FlameError>;
    fn update_application_state(
        &self,
        id: ApplicationID,
        state: ApplicationState,
    ) -> Result<Application, FlameError>;
    fn delete_application(&self, id: ApplicationID) -> Result<(), FlameError>;
    fn update_application(
        &self,
        id: String,
        attr: ApplicationAttributes,
    ) -> Result<Application, FlameError>;
    fn get_application(&self, id: ApplicationID) -> Result<Application, FlameError>;
    fn find_applications(
        &self,
        filter: Option<&ApplicationFilter>,
    ) -> Result<Vec<Application>, FlameError>;
    // Session operations
    fn create_session(&self, attr: SessionAttributes) -> Result<Session, FlameError>;
    fn get_session(&self, id: SessionID) -> Result<Session, FlameError>;
    fn open_session(
        &self,
        id: SessionID,
        spec: Option<SessionAttributes>,
    ) -> Result<Session, FlameError>;
    /// Close a session and return its final task counts after pending cancellation.
    /// Persistent engines derive counts from records; none maintains aggregate counts.
    /// Repeated close returns the closed counts without changing task states.
    fn close_session(&self, id: SessionID) -> Result<Session, FlameError>;
    /// Set the state of an existing session. `NotFound` if it does not exist;
    /// `InvalidState` (nothing written) if it is `Closed`, which is terminal.
    fn update_session_state(
        &self,
        id: SessionID,
        state: SessionState,
    ) -> Result<Session, FlameError>;
    fn delete_session(&self, id: SessionID) -> Result<Session, FlameError>;

    /// Load session headers without retaining credentials or payloads. Closed
    /// sessions include their final task counters reconstructed from headers.
    fn find_session_metadata(&self) -> Result<Vec<Session>, FlameError>;

    // Task operations
    fn create_task(
        &self,
        ssn_id: SessionID,
        task_input: Option<TaskInput>,
        options: Option<TaskOptions>,
    ) -> Result<Task, FlameError>;

    #[allow(dead_code)]
    fn get_task(&self, gid: TaskGID) -> Result<Task, FlameError>;

    fn retry_task(&self, gid: TaskGID) -> Result<Task, FlameError>;

    /// Apply a mutation using the active cache snapshot's identity and return
    /// the engine's updated record.
    fn update_task_state(
        &self,
        current: Task,
        task_state: TaskState,
        message: Option<String>,
    ) -> Result<Task, FlameError>;

    fn update_task_result(
        &self,
        current: Task,
        task_result: TaskResult,
    ) -> Result<Task, FlameError>;

    /// Capture matching task headers, ordered by creation time descending and
    /// numeric ID ascending. Recovery hydrates selected records through `get_task`.
    fn find_task_metadata(
        &self,
        filter: &TaskFilter,
    ) -> Result<crate::apis::Page<Task>, FlameError>;

    // Node operations
    fn create_node(&self, node: &Node) -> Result<Node, FlameError>;
    #[allow(dead_code)]
    fn get_node(&self, name: &str) -> Result<Option<Node>, FlameError>;
    fn update_node(&self, node: &Node) -> Result<Node, FlameError>;
    fn delete_node(&self, name: &str) -> Result<(), FlameError>;
    fn find_nodes(&self) -> Result<Vec<Node>, FlameError>;

    // Executor operations
    fn create_executor(&self, executor: &Executor) -> Result<Executor, FlameError>;
    #[allow(dead_code)]
    fn get_executor(&self, id: &ExecutorID) -> Result<Option<Executor>, FlameError>;
    fn update_executor(&self, executor: &Executor) -> Result<Executor, FlameError>;
    #[allow(dead_code)]
    fn update_executor_state(
        &self,
        id: &ExecutorID,
        state: ExecutorState,
    ) -> Result<Executor, FlameError>;
    fn delete_executor(&self, id: &ExecutorID) -> Result<(), FlameError>;
    fn find_executors(&self, node: Option<&str>) -> Result<Vec<Executor>, FlameError>;
}

/// Connect to a storage engine based on the URL scheme.
///
/// Supported URL schemes:
/// - `filesystem://`, `file://`, `fs://` - Filesystem-based storage
/// - `none` - In-memory only, no persistence (for non-recoverable workloads)
///
/// Path resolution:
/// - Triple slash (e.g., `fs:///data`) - Absolute path (`/data`)
/// - Double slash (e.g., `fs://data`) - Relative to FLAME_HOME (`${FLAME_HOME}/data`)
///
/// # Examples
///
/// ```ignore
/// // Filesystem storage (absolute path)
/// let engine = connect("fs:///var/lib/flame")?;
///
/// // Filesystem storage (relative to FLAME_HOME)
/// let engine = connect("fs://data")?;  // -> ${FLAME_HOME}/data
///
/// // None storage (in-memory only, no persistence)
/// let engine = connect("none")?;
/// ```
pub fn connect(url: &str) -> Result<EnginePtr, FlameError> {
    if url == "none" {
        none::NoneEngine::new_ptr(url)
    } else if url.starts_with("filesystem://")
        || url.starts_with("file://")
        || url.starts_with("fs://")
    {
        tracing::info!("Using filesystem storage engine: {}", url);
        filesystem::FilesystemEngine::new_ptr(url)
    } else {
        Err(FlameError::InvalidConfig(format!(
            "Unsupported storage URL <{url}>; use fs://, file://, filesystem:// or none"
        )))
    }
}
