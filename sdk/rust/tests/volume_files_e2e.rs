/*
Copyright 2026 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software distributed
under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
CONDITIONS OF ANY KIND, either express or implied. See the License for the
specific language governing permissions and limitations under the License.
*/

//! Real NFS acceptance, run explicitly after the Python fixture uploads python-*.
//! The fixture subsequently verifies rust-* through the real object cache.
//! All three FLAME_STORAGE_E2E_* inputs are mandatory when this test is selected.

use std::error::Error;
use std::path::PathBuf;

use flame_rs::{connect_with_config, VolumeFilter, VolumeState};

fn required_env(name: &str) -> Result<String, Box<dyn Error>> {
    let value = std::env::var(name)?;
    if value.trim().is_empty() {
        return Err(format!("{name} must not be empty").into());
    }
    Ok(value)
}

#[tokio::test]
#[ignore = "requires the explicitly prepared real NFS interoperability fixture"]
async fn real_nfs_file_interoperability() -> Result<(), Box<dyn Error>> {
    let config = required_env("FLAME_STORAGE_E2E_CONFIG")?;
    let name = required_env("FLAME_STORAGE_E2E_VOLUME")?;
    let files = PathBuf::from(required_env("FLAME_STORAGE_E2E_FILES")?);
    assert!(
        std::fs::metadata(&config)?.is_file(),
        "config must be a file"
    );
    assert!(files.is_dir(), "fixture files must be a directory");
    for file in ["empty.bin", "binary.bin", "large.bin"] {
        assert!(
            std::fs::metadata(files.join(file))?.is_file(),
            "fixture {file} must be a regular file"
        );
    }
    assert_eq!(std::fs::metadata(files.join("empty.bin"))?.len(), 0);
    assert!(std::fs::metadata(files.join("binary.bin"))?.len() > 0);
    assert!(std::fs::metadata(files.join("large.bin"))?.len() > 2 * 1024 * 1024);

    let connection = connect_with_config(Some(config)).await?;
    let volume = connection.get_volume(&name).await?;
    assert_eq!(volume.name(), name.to_ascii_lowercase());
    assert_eq!(volume.state, VolumeState::Ready);
    uuid::Uuid::parse_str(&volume.id)?;
    let listed = connection
        .list_volumes(Some(&VolumeFilter {
            names: vec![name],
            ..Default::default()
        }))
        .await?;
    assert_eq!(listed.len(), 1, "fixture volume must appear exactly once");
    assert_eq!(listed[0].id, volume.id);
    assert_eq!(listed[0].name(), volume.name());
    assert_eq!(listed[0].state, VolumeState::Ready);

    // Canonicalize because the SDK deliberately rejects symlink path ancestors
    // (including the /tmp alias used on some local development hosts).
    let temporary = tempfile::tempdir()?;
    let downloads = temporary.path().canonicalize()?;
    let files = files.canonicalize()?;
    for file in ["empty.bin", "binary.bin", "large.bin"] {
        let input = files.join(file);
        let download = downloads.join(file);
        volume
            .get_file(&format!("python-{file}"), &download, false)
            .await?;
        assert_eq!(
            std::fs::read(&download)?,
            std::fs::read(&input)?,
            "Python-to-Rust byte mismatch for {file}"
        );
        volume
            .put_file(&input, &format!("rust-{file}"), false)
            .await?;
    }
    Ok(())
}
