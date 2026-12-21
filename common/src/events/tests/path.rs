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

use super::derive_events_path;
use std::path::Path;

#[test]
fn test_flame_test_dir_set() {
    assert_eq!(
        derive_events_path(Some("test-root".into())),
        Path::new("test-root/events")
    );
}

#[test]
fn test_default_events_dir() {
    assert_eq!(derive_events_path(None), Path::new("events"));
}
