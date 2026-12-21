/*
Copyright 2025 The xflops Authors.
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
use crate::events::FsEventManager;

mod application;
mod data;
mod event_lifecycle;
mod eviction;
mod executor;
mod load_data;
mod node;
mod node_executor;
mod object;
mod session;
mod session_limit;
mod suspend;
mod task;

mod retention;

mod concurrency;
mod volume_parallel;

mod volume_events;

mod volume_defaults;
mod volume_list;

/// Isolated filesystem metadata for tests that previously used a global memory engine.
pub(super) fn filesystem_url() -> String {
    format!("fs://{}", tempfile::tempdir().unwrap().keep().display())
}
