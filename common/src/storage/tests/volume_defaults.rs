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
use crate::apis::{Volume, VolumeAttributes};
use crate::ctx::FlameVolumeDriver;

fn parameters(values: &[(&str, &str)]) -> HashMap<String, String> {
    values
        .iter()
        .map(|(key, value)| ((*key).into(), (*value).into()))
        .collect()
}

fn context(directory: &std::path::Path, server: &str) -> FlameClusterContext {
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", directory.display());
    context.cluster.volumes.insert(
        "nfs".into(),
        FlameVolumeDriver {
            endpoint: "unix:///unused/controller.sock".into(),
            parameters: parameters(&[
                ("server", server),
                ("share", "/export"),
                ("onDelete", "retain"),
            ]),
        },
    );
    context
}

fn request(name: &str) -> Volume {
    Volume::new(VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: Some(1024),
        read_only: false,
    })
}

#[tokio::test]
async fn backend_parameters_are_snapshotted_separately_per_driver() {
    let directory = tempfile::tempdir().unwrap();
    let mut context = context(directory.path(), "original");
    context.cluster.volumes.insert(
        "other".into(),
        FlameVolumeDriver {
            endpoint: "unix:///unused/other.sock".into(),
            parameters: parameters(&[("server", "other-backend")]),
        },
    );
    let storage = new_ptr(&context).await.unwrap();
    let mut proposed = request("media");
    // Internal callers cannot replace the operator's backend snapshot either.
    proposed.parameters = parameters(&[("server", "untrusted")]);
    let created = storage.create_volume(&proposed).await.unwrap();
    let expected = parameters(&[
        ("server", "original"),
        ("share", "/export"),
        ("onDelete", "retain"),
    ]);
    assert!(created.attributes.parameters.is_empty());
    assert_eq!(created.parameters, expected);
    assert_eq!(
        storage
            .engine
            .get_volume("media")
            .await
            .unwrap()
            .unwrap()
            .parameters,
        expected
    );
    assert_eq!(
        storage.create_volume(&proposed).await.unwrap().id,
        created.id
    );
    let mut other = request("other");
    other.attributes.driver = "other".into();
    assert_eq!(
        storage.create_volume(&other).await.unwrap().parameters,
        parameters(&[("server", "other-backend")])
    );
    let mut unconfigured = request("unconfigured");
    unconfigured.attributes.driver = "unconfigured".into();
    unconfigured.parameters = parameters(&[("server", "untrusted")]);
    assert!(storage
        .create_volume(&unconfigured)
        .await
        .unwrap()
        .parameters
        .is_empty());
}

#[tokio::test]
async fn unsupported_experimental_options_are_rejected_before_creation() {
    let directory = tempfile::tempdir().unwrap();
    let storage = new_ptr(&context(directory.path(), "original"))
        .await
        .unwrap();
    for key in [
        "server",
        "share",
        "mountPermissions",
        "onDelete",
        "unknown-experiment",
    ] {
        let mut proposed = request("media");
        proposed
            .attributes
            .parameters
            .insert(key.into(), "client-value".into());
        assert!(matches!(storage.create_volume(&proposed).await,
            Err(FlameError::InvalidConfig(message)) if message.contains("experimental options")));
        assert!(storage.engine.get_volume("media").await.unwrap().is_none());
        assert!(storage.get_volume("media").await.unwrap().is_none());
    }
    storage.create_volume(&request("media")).await.unwrap();
}

async fn changed_defaults_preserve_existing(load: bool) {
    let directory = tempfile::tempdir().unwrap();
    let original = {
        let storage = new_ptr(&context(directory.path(), "original"))
            .await
            .unwrap();
        storage.create_volume(&request("media")).await.unwrap()
    };
    let mut changed = context(directory.path(), "changed");
    changed
        .cluster
        .volumes
        .get_mut("nfs")
        .unwrap()
        .parameters
        .insert("new-default".into(), "new".into());
    let storage = new_ptr(&changed).await.unwrap();
    if load {
        storage.load_data().await.unwrap();
    }
    let retried = storage.create_volume(&request("MEDIA")).await.unwrap();
    assert_eq!(retried.id, original.id);
    assert_eq!(retried.attributes, original.attributes);
    assert_eq!(retried.parameters, original.parameters);
    let mut conflict = request("media");
    conflict
        .attributes
        .parameters
        .insert("server".into(), "changed".into());
    assert!(matches!(
        storage.create_volume(&conflict).await,
        Err(FlameError::InvalidConfig(_))
    ));
    let mut capacity = request("media");
    capacity.attributes.capacity_bytes = Some(2048);
    assert!(matches!(
        storage.create_volume(&capacity).await,
        Err(FlameError::AlreadyExist(_))
    ));
    let new = storage.create_volume(&request("new")).await.unwrap();
    assert_eq!(new.parameters["server"], "changed");
    assert_eq!(new.parameters["new-default"], "new");
    let persisted = storage.engine.get_volume("media").await.unwrap().unwrap();
    assert_eq!(persisted.attributes, original.attributes);
    assert_eq!(persisted.parameters, original.parameters);
}

#[tokio::test]
async fn restart_and_configuration_changes_keep_persisted_defaults() {
    changed_defaults_preserve_existing(true).await;
}

#[tokio::test]
async fn uncached_creation_retry_keeps_persisted_defaults() {
    changed_defaults_preserve_existing(false).await;
}

#[tokio::test]
async fn omitted_driver_selects_a_configured_alias_and_explicit_driver_wins() {
    let directory = tempfile::tempdir().unwrap();
    let mut context = context(directory.path(), "nfs-backend");
    context.cluster.volumes.clear();
    for (alias, server) in [
        ("primary", "primary-backend"),
        ("secondary", "secondary-backend"),
    ] {
        context.cluster.volumes.insert(
            alias.into(),
            FlameVolumeDriver {
                endpoint: "unix:///unused/controller.sock".into(),
                parameters: parameters(&[("server", server)]),
            },
        );
    }
    let storage = new_ptr(&context).await.unwrap();
    let mut implicit = request("implicit");
    implicit.attributes.driver.clear();
    let created = storage.create_volume(&implicit).await.unwrap();
    let selected = context
        .cluster
        .volumes
        .get(&created.attributes.driver)
        .unwrap();
    assert_eq!(created.parameters, selected.parameters);
    assert_eq!(
        storage
            .create_volume(&implicit)
            .await
            .unwrap()
            .attributes
            .driver,
        created.attributes.driver
    );
    let mut explicit = request("explicit");
    explicit.attributes.driver = "secondary".into();
    let created = storage.create_volume(&explicit).await.unwrap();
    assert_eq!(created.attributes.driver, "secondary");
    assert_eq!(created.parameters["server"], "secondary-backend");
}

#[tokio::test]
async fn omitted_driver_with_no_config_does_not_create_intent() {
    let directory = tempfile::tempdir().unwrap();
    let mut context = context(directory.path(), "original");
    context.cluster.volumes.clear();
    let storage = new_ptr(&context).await.unwrap();
    let mut implicit = request("media");
    implicit.attributes.driver.clear();
    assert!(matches!(
        storage.create_volume(&implicit).await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert!(storage.engine.get_volume("media").await.unwrap().is_none());
}

#[tokio::test]
async fn omitted_driver_retry_uses_persisted_selection_after_reconfiguration_or_removal() {
    for load in [false, true] {
        for remove in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut implicit = request("media");
            implicit.attributes.driver.clear();
            let original = {
                let storage = new_ptr(&context(directory.path(), "original"))
                    .await
                    .unwrap();
                storage.create_volume(&implicit).await.unwrap()
            };
            let mut changed = context(directory.path(), "changed");
            changed.cluster.volumes.clear();
            if !remove {
                changed.cluster.volumes.insert(
                    "replacement".into(),
                    FlameVolumeDriver {
                        endpoint: "unix:///unused/controller.sock".into(),
                        parameters: parameters(&[("server", "other-backend")]),
                    },
                );
            }
            let storage = new_ptr(&changed).await.unwrap();
            if load {
                storage.load_data().await.unwrap();
            }
            let retried = storage.create_volume(&implicit).await.unwrap();
            assert_eq!(retried.id, original.id);
            assert_eq!(retried.attributes.driver, "nfs");
            assert_eq!(retried.parameters, original.parameters);
        }
    }
}

#[tokio::test]
async fn backend_parameter_snapshot_and_chosen_driver_are_immutable() {
    let directory = tempfile::tempdir().unwrap();
    let storage = new_ptr(&context(directory.path(), "original"))
        .await
        .unwrap();
    let original = storage.create_volume(&request("media")).await.unwrap();
    let mut changed = original.clone();
    changed.attributes.driver = "other".into();
    assert!(matches!(
        storage.engine.update_volume(&changed).await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert!(matches!(
        storage.create_volume(&changed).await,
        Err(FlameError::AlreadyExist(_))
    ));
    assert_eq!(
        storage
            .engine
            .get_volume("media")
            .await
            .unwrap()
            .unwrap()
            .attributes
            .driver,
        "nfs"
    );
    let mut changed = original.clone();
    changed
        .parameters
        .insert("server".into(), "replacement".into());
    assert!(matches!(
        storage.engine.update_volume(&changed).await,
        Err(FlameError::InvalidConfig(_))
    ));
    assert_eq!(
        storage
            .engine
            .get_volume("media")
            .await
            .unwrap()
            .unwrap()
            .parameters,
        original.parameters
    );
}
