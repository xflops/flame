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

use super::types::SessionMetadata;
use crate::FlameError;
use bytes::Bytes;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// The per-session files that are opened once and shared for positional I/O.
#[derive(Clone, Copy)]
pub(super) enum Part {
    Tasks,
    Inputs,
    Outputs,
    Affinity,
}

impl Part {
    pub(super) const COUNT: usize = 4;

    pub(super) fn file_name(self) -> &'static str {
        match self {
            Part::Tasks => "tasks.bin",
            Part::Inputs => "inputs.bin",
            Part::Outputs => "outputs.bin",
            Part::Affinity => "affinity.bin",
        }
    }
}

/// Positional byte operations shared by filesystem and memory payload parts.
pub(super) trait PayloadPart: Send + Sync {
    fn len(&self) -> io::Result<u64>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_all_at(&self, buffer: &[u8], offset: u64) -> io::Result<()>;
}

impl PayloadPart for fs::File {
    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        fs::File::set_len(self, len)
    }

    fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        FileExt::read_exact_at(self, buffer, offset)
    }

    fn write_all_at(&self, buffer: &[u8], offset: u64) -> io::Result<()> {
        FileExt::write_all_at(self, buffer, offset)
    }
}

#[derive(Default)]
struct MemoryPart(RwLock<Vec<u8>>);

impl PayloadPart for MemoryPart {
    fn len(&self) -> io::Result<u64> {
        Ok(self
            .0
            .read()
            .map_err(|_| io::Error::other("Payload lock poisoned"))?
            .len() as u64)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let len = usize::try_from(len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Payload length exceeds address space",
            )
        })?;
        let mut data = self
            .0
            .write()
            .map_err(|_| io::Error::other("Payload lock poisoned"))?;
        if len > data.len() {
            let additional = len - data.len();
            data.try_reserve(additional).map_err(io::Error::other)?;
        }
        data.resize(len, 0);
        Ok(())
    }

    fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let data = self
            .0
            .read()
            .map_err(|_| io::Error::other("Payload lock poisoned"))?;
        let start = usize::try_from(offset).map_err(|_| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Payload offset exceeds address space",
            )
        })?;
        let end = start.checked_add(buffer.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "Payload range overflow")
        })?;
        let source = data.get(start..end).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "Payload range is not written")
        })?;
        buffer.copy_from_slice(source);
        Ok(())
    }

    fn write_all_at(&self, buffer: &[u8], offset: u64) -> io::Result<()> {
        if buffer.is_empty() {
            return Ok(());
        }
        let start = usize::try_from(offset).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Payload offset exceeds address space",
            )
        })?;
        let end = start
            .checked_add(buffer.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Payload range overflow"))?;
        let mut data = self
            .0
            .write()
            .map_err(|_| io::Error::other("Payload lock poisoned"))?;
        if end > data.len() {
            let additional = end - data.len();
            data.try_reserve(additional).map_err(io::Error::other)?;
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(buffer);
        Ok(())
    }
}

/// One byte-storage implementation with shared immutable append allocation.
pub(super) struct PayloadFile {
    storage: Box<dyn PayloadPart>,
    end: AtomicU64,
}

impl PayloadFile {
    pub(super) fn new(storage: impl PayloadPart + 'static) -> Result<Self, FlameError> {
        let end = storage
            .len()
            .map_err(|e| FlameError::Storage(format!("Failed to stat payload: {e}")))?;
        Ok(Self {
            storage: Box::new(storage),
            end: AtomicU64::new(end),
        })
    }

    pub(super) fn len(&self) -> io::Result<u64> {
        self.storage.len()
    }
    pub(super) fn set_len(&self, len: u64) -> io::Result<()> {
        self.storage.set_len(len)
    }
    pub(super) fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        self.storage.read_exact_at(buffer, offset)
    }
    pub(super) fn write_all_at(&self, buffer: &[u8], offset: u64) -> io::Result<()> {
        self.storage.write_all_at(buffer, offset)
    }

    /// A failed write leaves an unreferenced range; other reservations may follow it.
    pub(super) fn append(&self, name: &str, data: &[u8]) -> Result<u64, FlameError> {
        let len = data.len() as u64;
        let mut offset = self.end.load(Ordering::Acquire);
        loop {
            let next = offset.checked_add(len).ok_or_else(|| {
                FlameError::Storage(format!("Offset overflow appending to {name}"))
            })?;
            match self
                .end
                .compare_exchange_weak(offset, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(current) => offset = current,
            }
        }
        self.write_all_at(data, offset)
            .map_err(|e| FlameError::Storage(format!("Failed to write to {name}: {e}")))?;
        Ok(offset)
    }
}

/// Session persistence contract selected once by the factory.
pub(super) trait PayloadStorage: Send + Sync {
    fn initialize(
        &self,
        metadata: &SessionMetadata,
        common_data: Option<Bytes>,
    ) -> Result<(), FlameError>;
    fn write_metadata(&self, metadata: &SessionMetadata) -> Result<(), FlameError>;
    fn common_data(&self, metadata: &SessionMetadata) -> Result<Option<Bytes>, FlameError>;
    fn tokens(&self, metadata: &SessionMetadata) -> Result<HashMap<String, String>, FlameError>;
    fn part(&self, part: Part, closed: bool) -> Result<Arc<PayloadFile>, FlameError>;
    fn part_len(&self, part: Part) -> Result<u64, FlameError>;
    fn closed_counts(&self, counts: crate::apis::TaskCounts) -> Option<crate::apis::TaskCounts>;
    fn release(&self, closed: bool);
    fn delete(&self) -> Result<(), FlameError>;
    fn stale(&self, history: &Path) -> Result<(), FlameError>;
    #[cfg(test)]
    fn files(&self) -> &[Mutex<Option<Arc<PayloadFile>>>; Part::COUNT];
}

pub(super) fn connect(dir: PathBuf, recoverable: bool) -> Box<dyn PayloadStorage> {
    if recoverable {
        Box::new(FilesystemPayloadStorage {
            dir,
            files: Default::default(),
        })
    } else {
        Box::new(MemoryPayloadStorage {
            data: Mutex::new(MemoryPayload::default()),
            files: Default::default(),
        })
    }
}

struct FilesystemPayloadStorage {
    dir: PathBuf,
    files: [Mutex<Option<Arc<PayloadFile>>>; Part::COUNT],
}

struct MemoryPayloadStorage {
    data: Mutex<MemoryPayload>,
    files: [Mutex<Option<Arc<PayloadFile>>>; Part::COUNT],
}

#[derive(Default)]
struct MemoryPayload {
    common_data: Option<Bytes>,
    closed: bool,
}

impl FilesystemPayloadStorage {
    fn open_part(&self, part: Part, create: bool) -> Result<Arc<PayloadFile>, FlameError> {
        let path = self.dir.join(part.file_name());
        // Positional writes on an O_APPEND file ignore offsets on Linux.
        let file = fs::OpenOptions::new()
            .read(true)
            .write(create)
            .create(create)
            .truncate(false)
            .open(&path)
            .map_err(|e| FlameError::Storage(format!("Failed to open {path:?}: {e}")))?;
        PayloadFile::new(file).map(Arc::new)
    }
}

impl PayloadStorage for FilesystemPayloadStorage {
    fn initialize(
        &self,
        metadata: &SessionMetadata,
        common_data: Option<Bytes>,
    ) -> Result<(), FlameError> {
        let dir = &self.dir;
        if fs::read_to_string(dir.join("metadata"))
            .ok()
            .and_then(|text| serde_json::from_str::<SessionMetadata>(&text).ok())
            .is_some()
        {
            return Err(FlameError::AlreadyExist(format!(
                "Session '{}' already exists",
                metadata.id
            )));
        }
        fs::create_dir_all(dir)
            .map_err(|e| FlameError::Storage(format!("Failed to create session directory: {e}")))?;
        if let Some(data) = common_data {
            fs::write(dir.join("common_data.bin"), data)
                .map_err(|e| FlameError::Storage(format!("Failed to write common data: {e}")))?;
        }
        for part in [Part::Tasks, Part::Inputs, Part::Outputs] {
            fs::write(dir.join(part.file_name()), []).map_err(|e| {
                FlameError::Storage(format!("Failed to create {}: {e}", part.file_name()))
            })?;
        }
        self.write_metadata(metadata)
    }
    fn write_metadata(&self, metadata: &SessionMetadata) -> Result<(), FlameError> {
        let text = serde_json::to_string_pretty(metadata).map_err(|e| {
            FlameError::Storage(format!("Failed to serialize session metadata: {e}"))
        })?;
        let temporary = self.dir.join("metadata.tmp");
        fs::write(&temporary, text)
            .map_err(|e| FlameError::Storage(format!("Failed to write session metadata: {e}")))?;
        fs::rename(temporary, self.dir.join("metadata"))
            .map_err(|e| FlameError::Storage(format!("Failed to rename session metadata: {e}")))?;
        Ok(())
    }
    fn common_data(&self, metadata: &SessionMetadata) -> Result<Option<Bytes>, FlameError> {
        if metadata.common_data_len == 0 {
            return Ok(None);
        }
        Ok(fs::read(self.dir.join("common_data.bin"))
            .ok()
            .map(Bytes::from))
    }
    fn tokens(&self, metadata: &SessionMetadata) -> Result<HashMap<String, String>, FlameError> {
        if metadata.state != crate::apis::SessionState::Closed as i32 {
            return Ok(metadata.tokens.clone());
        }
        let text = fs::read_to_string(self.dir.join("metadata"))
            .map_err(|e| FlameError::Storage(format!("Failed to read session metadata: {e}")))?;
        let persisted: SessionMetadata = serde_json::from_str(&text)
            .map_err(|e| FlameError::Storage(format!("Failed to parse session metadata: {e}")))?;
        Ok(persisted.tokens)
    }
    fn part(&self, part: Part, closed: bool) -> Result<Arc<PayloadFile>, FlameError> {
        if closed {
            return self.open_part(part, false);
        }
        let mut slot = self.files[part as usize].lock().map_err(super::poisoned)?;
        if let Some(file) = slot.as_ref() {
            return Ok(file.clone());
        }
        let file = self.open_part(part, true)?;
        *slot = Some(file.clone());
        Ok(file)
    }
    fn part_len(&self, part: Part) -> Result<u64, FlameError> {
        fs::metadata(self.dir.join(part.file_name()))
            .map(|m| m.len())
            .map_err(|e| FlameError::Storage(format!("Cannot stat task records: {e}")))
    }
    fn closed_counts(&self, _counts: crate::apis::TaskCounts) -> Option<crate::apis::TaskCounts> {
        None
    }
    fn release(&self, _closed: bool) {
        release_parts(&self.files);
    }
    fn delete(&self) -> Result<(), FlameError> {
        fs::remove_dir_all(&self.dir)
            .map_err(|e| FlameError::Storage(format!("Failed to delete session: {e}")))
    }
    fn stale(&self, history: &Path) -> Result<(), FlameError> {
        fs::create_dir_all(history)
            .map_err(|e| FlameError::Storage(format!("Failed to create history directory: {e}")))?;
        if !fs::symlink_metadata(history)
            .map_err(|e| FlameError::Storage(format!("Cannot inspect history directory: {e}")))?
            .file_type()
            .is_dir()
        {
            return Err(FlameError::Storage(
                "History path is not a directory".into(),
            ));
        }
        fs::rename(&self.dir, history.join(uuid::Uuid::new_v4().to_string()))
            .map_err(|e| FlameError::Storage(format!("Failed to move session to history: {e}")))
    }
    #[cfg(test)]
    fn files(&self) -> &[Mutex<Option<Arc<PayloadFile>>>; Part::COUNT] {
        &self.files
    }
}

impl PayloadStorage for MemoryPayloadStorage {
    fn initialize(
        &self,
        _metadata: &SessionMetadata,
        common_data: Option<Bytes>,
    ) -> Result<(), FlameError> {
        self.data.lock().map_err(super::poisoned)?.common_data = common_data;
        Ok(())
    }
    fn write_metadata(&self, _metadata: &SessionMetadata) -> Result<(), FlameError> {
        Ok(())
    }
    fn common_data(&self, _metadata: &SessionMetadata) -> Result<Option<Bytes>, FlameError> {
        Ok(self
            .data
            .lock()
            .map_err(super::poisoned)?
            .common_data
            .clone())
    }
    fn tokens(&self, metadata: &SessionMetadata) -> Result<HashMap<String, String>, FlameError> {
        Ok(metadata.tokens.clone())
    }
    fn part(&self, part: Part, _closed: bool) -> Result<Arc<PayloadFile>, FlameError> {
        if self.data.lock().map_err(super::poisoned)?.closed {
            return Err(FlameError::NotFound(
                "Memory session payload was released".into(),
            ));
        }
        let mut slot = self.files[part as usize].lock().map_err(super::poisoned)?;
        if let Some(file) = slot.as_ref() {
            return Ok(file.clone());
        }
        let file = Arc::new(PayloadFile::new(MemoryPart::default())?);
        *slot = Some(file.clone());
        Ok(file)
    }
    fn part_len(&self, part: Part) -> Result<u64, FlameError> {
        self.part(part, false)?
            .len()
            .map_err(|e| FlameError::Storage(format!("Cannot stat task records: {e}")))
    }
    fn closed_counts(&self, counts: crate::apis::TaskCounts) -> Option<crate::apis::TaskCounts> {
        Some(counts)
    }
    fn release(&self, closed: bool) {
        // Suspension frees all task buffers. The next task starts a fresh record
        // sequence at ID 1. Only close retires the session's common data.
        if closed {
            if let Ok(mut data) = self.data.lock() {
                data.common_data = None;
                data.closed = true;
            }
        }
        release_parts(&self.files);
    }
    fn delete(&self) -> Result<(), FlameError> {
        Ok(())
    }
    fn stale(&self, _history: &Path) -> Result<(), FlameError> {
        Ok(())
    }
    #[cfg(test)]
    fn files(&self) -> &[Mutex<Option<Arc<PayloadFile>>>; Part::COUNT] {
        &self.files
    }
}

fn release_parts(files: &[Mutex<Option<Arc<PayloadFile>>>; Part::COUNT]) {
    for slot in files {
        if let Ok(mut slot) = slot.lock() {
            *slot = None;
        }
    }
}
