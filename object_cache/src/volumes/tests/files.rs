/*
Copyright 2026 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use super::*;
use std::fs;
use std::os::unix::fs::symlink;

fn header(path: &str, data: &[u8]) -> VolumeFileHeader {
    VolumeFileHeader {
        volume_name: "workspace".into(),
        path: path.into(),
        size: data.len() as u64,
        sha256: Sha256::digest(data).to_vec(),
    }
}

fn put(root: &Path, path: &str, data: &[u8], overwrite: bool) -> Result<(), Status> {
    let mut upload = Upload::new(root, header(path, data))?;
    for chunk in data.chunks(CHUNK_SIZE) {
        upload.write(chunk)?;
    }
    upload.finish(overwrite)
}

#[test]
fn regular_binary_and_empty_files_publish_atomically_and_roundtrip() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("nested")).unwrap();
    for data in [vec![], vec![0, 255, 1], vec![7; CHUNK_SIZE + 17]] {
        put(directory.path(), "nested/data", &data, true).unwrap();
        let mut file = open_download(directory.path(), "nested/data").unwrap();
        let actual = download_header(&mut file, "workspace".into(), "nested/data".into(), || {
            false
        })
        .unwrap();
        assert_eq!(actual, header("nested/data", &data));
        let mut result = Vec::new();
        file.read_to_end(&mut result).unwrap();
        assert_eq!(result, data);
    }
}

#[test]
fn corrupt_truncated_and_oversize_uploads_preserve_existing_destination() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("data");
    fs::write(&target, b"original").unwrap();
    for (bytes, expected_size, expected_digest) in [
        (b"bad".as_slice(), 3, Sha256::digest(b"new").to_vec()),
        (b"ne".as_slice(), 3, Sha256::digest(b"new").to_vec()),
        (b"extra".as_slice(), 3, Sha256::digest(b"new").to_vec()),
    ] {
        let mut expected = header("data", b"new");
        expected.size = expected_size;
        expected.sha256 = expected_digest;
        {
            let mut upload = Upload::new(directory.path(), expected).unwrap();
            if upload.write(bytes).is_ok() {
                assert_eq!(
                    upload.finish(true).unwrap_err().code(),
                    tonic::Code::DataLoss
                );
            }
        }
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
    {
        let mut upload = Upload::new(directory.path(), header("data", b"new")).unwrap();
        assert_eq!(
            upload.write(&vec![0; CHUNK_SIZE + 1]).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }
    assert_eq!(fs::read(&target).unwrap(), b"original");
}

#[test]
fn atomic_no_overwrite_rejects_existing_files_and_competing_publishers() {
    let directory = tempfile::tempdir().unwrap();
    let mut first = Upload::new(directory.path(), header("data", b"first")).unwrap();
    let mut second = Upload::new(directory.path(), header("data", b"second")).unwrap();
    first.write(b"first").unwrap();
    second.write(b"second").unwrap();
    first.finish(false).unwrap();
    assert_eq!(
        second.finish(false).unwrap_err().code(),
        tonic::Code::AlreadyExists
    );
    assert_eq!(fs::read(directory.path().join("data")).unwrap(), b"first");
    assert_eq!(
        put(directory.path(), "data", b"third", false)
            .unwrap_err()
            .code(),
        tonic::Code::AlreadyExists
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn invalid_paths_symlinks_and_special_files_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), b"original").unwrap();
    symlink(outside.path(), directory.path().join("link")).unwrap();
    symlink(
        outside.path().join("secret"),
        directory.path().join("file-link"),
    )
    .unwrap();
    fs::create_dir(directory.path().join("directory")).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(directory.path().join("fifo"))
        .status()
        .unwrap()
        .success());
    for path in [
        "",
        "/secret",
        "../secret",
        "a/../secret",
        "./secret",
        "a//b",
        "a/",
        "a\0b",
        "link/secret",
        "file-link",
        "directory",
        "fifo",
    ] {
        assert!(
            put(directory.path(), path, b"replace", true).is_err(),
            "{path:?}"
        );
        assert!(open_download(directory.path(), path).is_err(), "{path:?}");
    }
    assert_eq!(
        fs::read(outside.path().join("secret")).unwrap(),
        b"original"
    );
}

#[test]
fn opened_parent_cannot_be_redirected_by_a_symlink_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("nested")).unwrap();
    let mut upload = Upload::new(directory.path(), header("nested/data", b"new")).unwrap();
    fs::rename(
        directory.path().join("nested"),
        directory.path().join("original-parent"),
    )
    .unwrap();
    symlink(outside.path(), directory.path().join("nested")).unwrap();
    upload.write(b"new").unwrap();
    upload.finish(true).unwrap();
    assert!(!outside.path().join("data").exists());
    assert_eq!(
        fs::read(directory.path().join("original-parent/data")).unwrap(),
        b"new"
    );
}

#[test]
fn header_requires_valid_name_path_and_exact_digest_length() {
    let mut valid = header("file", b"");
    for length in [0, 31, 33] {
        valid.sha256 = vec![0; length];
        assert_eq!(
            validate_header(&valid).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }
    valid.sha256 = Sha256::digest([]).to_vec();
    valid.volume_name = "../invalid".into();
    assert!(validate_header(&valid).is_err());
}
