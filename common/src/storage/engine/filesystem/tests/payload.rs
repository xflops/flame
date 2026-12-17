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

use super::super::payload::{connect, Part};
use super::super::types::SessionMetadata;
use std::sync::Arc;
use tempfile::TempDir;

#[test]
fn test_concurrent_payload_appends_reserve_distinct_ranges() {
    let dir = TempDir::new().unwrap();
    for recoverable in [false, true] {
        let storage = connect(dir.path().join(recoverable.to_string()), recoverable);
        storage
            .initialize(
                &SessionMetadata {
                    recoverable,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let file = storage.part(Part::Inputs, false).unwrap();
        let mut threads = vec![];
        for tag in 0..8u8 {
            let file = file.clone();
            threads.push(std::thread::spawn(move || {
                (0..25)
                    .map(|_| (tag, file.append("payload.bin", &[tag; 8]).unwrap()))
                    .collect::<Vec<_>>()
            }));
        }
        let mut written: Vec<_> = threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect();
        written.sort_by_key(|(_, offset)| *offset);

        for (index, (tag, offset)) in written.iter().enumerate() {
            assert_eq!(
                *offset,
                index as u64 * 8,
                "ranges are unique and contiguous"
            );
            let mut buffer = [0u8; 8];
            file.read_exact_at(&mut buffer, *offset).unwrap();
            assert_eq!(buffer, [*tag; 8]);
        }
    }
}

#[test]
fn payload_ranges_and_truncation_match_for_both_backings() {
    let dir = TempDir::new().unwrap();
    for recoverable in [false, true] {
        let storage = connect(dir.path().join(recoverable.to_string()), recoverable);
        storage
            .initialize(
                &SessionMetadata {
                    recoverable,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let payload = storage.part(Part::Inputs, false).unwrap();
        payload.write_all_at(b"data", 3).unwrap();
        assert_eq!(payload.len().unwrap(), 7);
        let mut bytes = [0; 7];
        payload.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"\0\0\0data");
        payload.set_len(4).unwrap();
        assert_eq!(
            payload.read_exact_at(&mut bytes, 0).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert!(payload.write_all_at(b"x", u64::MAX).is_err());
        assert_eq!(payload.len().unwrap(), 4);
        payload.set_len(7).unwrap();
        payload.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"\0\0\0d\0\0\0");
    }
}

#[test]
fn memory_suspend_releases_task_parts_and_close_releases_common_data() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session");
    let payload = connect(path.clone(), false);
    let metadata = SessionMetadata {
        recoverable: false,
        id: "memory".into(),
        common_data_len: 6,
        ..Default::default()
    };
    payload
        .initialize(&metadata, Some(bytes::Bytes::from_static(b"common")))
        .unwrap();
    let parts = [Part::Tasks, Part::Inputs, Part::Outputs, Part::Affinity];
    let held = parts.map(|part| {
        let file = payload.part(part, false).unwrap();
        file.append("task data", b"input").unwrap();
        Arc::downgrade(&file)
    });
    payload.release(false);
    assert!(held.iter().all(|part| part.upgrade().is_none()));
    assert_eq!(
        payload.common_data(&metadata).unwrap().as_deref(),
        Some(&b"common"[..])
    );
    for part in parts {
        assert_eq!(payload.part_len(part).unwrap(), 0);
    }
    let fresh = Arc::downgrade(&payload.part(Part::Inputs, false).unwrap());
    payload.release(true);
    assert!(fresh.upgrade().is_none());
    assert!(payload.common_data(&metadata).unwrap().is_none());
    assert!(matches!(
        payload.part(Part::Inputs, true),
        Err(crate::FlameError::NotFound(_))
    ));
    assert!(payload.part_len(Part::Tasks).is_err());
    payload.write_metadata(&metadata).unwrap();
    payload.stale(&directory.path().join("history")).unwrap();
    payload.delete().unwrap();
    assert!(!path.exists());
    assert!(!directory.path().join("history").exists());
}
