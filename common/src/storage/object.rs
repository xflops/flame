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

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::prelude::*;
use std::io::SeekFrom;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde_derive::Deserialize;
use serde_derive::Serialize;
use stdng::trace_fn;

use crate::FlameError;

pub type ObjectId = u64;

pub trait Object {
    fn id(&self) -> ObjectId;
    fn set_id(&mut self, id: ObjectId);
    fn subject(&self) -> ObjectId;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Metadata {
    size: usize,
}

pub struct Filter {
    pub subject: ObjectId,
}

pub struct ObjectStorage {
    metadata: Metadata,
    metadata_file: File,
    metadata_file_path: PathBuf,

    subjects: HashMap<ObjectId, Vec<ObjectId>>,
    subjects_file: File,
    subjects_file_path: PathBuf,

    data: File,
    data_file_path: PathBuf,
}

impl ObjectStorage {
    pub fn new(path: &str, name: &str) -> Result<Self, FlameError> {
        trace_fn!("ObjectStorage::new");

        let metadata_file_path = PathBuf::from(format!("{}/{}.json", path, name));
        let subjects_file_path = PathBuf::from(format!("{}/{}.csv", path, name));
        let data_file_path = PathBuf::from(format!("{}/{}.dat", path, name));

        let data = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&data_file_path)?;

        let subjects_file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .truncate(false)
            .open(&subjects_file_path)?;

        let metadata_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&metadata_file_path)?;

        let subjects = HashMap::new();
        let mut storage = ObjectStorage {
            metadata: Metadata { size: 0 },
            metadata_file,
            metadata_file_path,
            subjects,
            subjects_file,
            subjects_file_path,
            data,
            data_file_path,
        };

        storage.reload()?;

        Ok(storage)
    }

    pub fn save<T: Object + serde::Serialize + Clone>(
        &mut self,
        object: &T,
    ) -> Result<T, FlameError> {
        trace_fn!("ObjectStorage::save");

        let mut obj = object.clone();
        obj.set_id(self.next_id()?);

        let data = postcard::to_allocvec(&obj).map_err(|e| FlameError::Internal(e.to_string()))?;

        tracing::debug!("save data: {:?}", data);

        if self.metadata.size == 0 {
            self.metadata.size = data.len();
            let metadata_str = serde_json::to_string(&self.metadata)
                .map_err(|e| FlameError::Internal(e.to_string()))?;
            self.metadata_file.write_all(metadata_str.as_bytes())?;
            self.metadata_file.flush()?;
        }

        self.write_data(obj.id(), &data)?;

        self.update_subjects(obj.id(), obj.subject())?;

        Ok(obj)
    }

    pub fn update<T: Object + serde::Serialize + Clone>(
        &mut self,
        object: &T,
    ) -> Result<T, FlameError> {
        trace_fn!("ObjectStorage::update");
        let data =
            postcard::to_allocvec(object).map_err(|e| FlameError::Internal(e.to_string()))?;

        tracing::debug!("update data: {:?}", data);

        self.write_data(object.id(), &data)?;

        Ok(object.clone())
    }

    pub fn load<T: Object + DeserializeOwned>(&mut self, id: ObjectId) -> Result<T, FlameError> {
        trace_fn!("ObjectStorage::load");

        self.seek(id)?;

        let mut object = vec![0u8; self.metadata.size];
        self.data.read_exact(&mut object)?;

        tracing::debug!("load data: {:?}", object);

        let (object, _) =
            postcard::take_from_bytes(&object).map_err(|e| FlameError::Internal(e.to_string()))?;

        Ok(object)
    }

    pub fn list<T: Object + DeserializeOwned>(
        &mut self,
        filter: Option<Filter>,
    ) -> Result<Vec<T>, FlameError> {
        let mut objects = vec![];
        let ids = if let Some(filter) = &filter {
            self.subjects
                .get(&filter.subject)
                .cloned()
                .unwrap_or(vec![])
        } else {
            self.subjects.values().flatten().cloned().collect()
        };

        for id in ids {
            let object = self.load::<T>(id)?;
            objects.push(object);
        }

        Ok(objects)
    }

    pub fn clear(&mut self) -> Result<(), FlameError> {
        fs::remove_file(&self.data_file_path).map_err(|e| {
            FlameError::Storage(format!(
                "failed to clear object storage data at <{}>: {}",
                self.data_file_path.to_string_lossy(),
                e
            ))
        })?;
        fs::remove_file(&self.subjects_file_path).map_err(|e| {
            FlameError::Storage(format!(
                "failed to clear object storage subjects at <{}>: {}",
                self.subjects_file_path.to_string_lossy(),
                e
            ))
        })?;
        fs::remove_file(&self.metadata_file_path).map_err(|e| {
            FlameError::Storage(format!(
                "failed to clear object storage metadata at <{}>: {}",
                self.metadata_file_path.to_string_lossy(),
                e
            ))
        })?;

        Ok(())
    }

    fn update_subjects(&mut self, id: ObjectId, subject: ObjectId) -> Result<(), FlameError> {
        writeln!(self.subjects_file, "{id},{subject}")?;

        self.subjects.entry(subject).or_default().push(id);

        Ok(())
    }

    fn load_subjects(&mut self) -> Result<(), FlameError> {
        let mut subjects = HashMap::new();
        for line in fs::read_to_string(&self.subjects_file_path)?.lines() {
            let pairs = line.split(',').collect::<Vec<&str>>();

            let id = pairs[0]
                .parse::<ObjectId>()
                .map_err(|e| FlameError::Internal(e.to_string()))?;
            let subject = pairs[1]
                .parse::<ObjectId>()
                .map_err(|e| FlameError::Internal(e.to_string()))?;

            subjects.entry(subject).or_insert(vec![]).push(id);
        }
        self.subjects = subjects;

        Ok(())
    }

    fn write_data(&mut self, id: ObjectId, data: &[u8]) -> Result<(), FlameError> {
        self.check_data_size(data.len())?;
        self.seek(id)?;

        tracing::debug!("write data to offset: {:?}", self.data.stream_position()?);

        self.data.write_all(data)?;
        self.data.flush()?;

        Ok(())
    }

    fn check_data_size(&self, data_size: usize) -> Result<(), FlameError> {
        if data_size != self.metadata.size {
            return Err(FlameError::InvalidState(format!(
                "data size mismatch: {} != {}",
                data_size, self.metadata.size
            )));
        }

        Ok(())
    }

    fn reload(&mut self) -> Result<(), FlameError> {
        self.load_metadata()?;
        self.load_subjects()?;

        Ok(())
    }

    fn load_metadata(&mut self) -> Result<(), FlameError> {
        let metadata_str = fs::read_to_string(&self.metadata_file_path)?;
        if metadata_str.is_empty() {
            self.metadata.size = 0;
            return Ok(());
        }

        self.metadata =
            serde_json::from_str(&metadata_str).map_err(|e| FlameError::Internal(e.to_string()))?;
        Ok(())
    }

    fn next_id(&mut self) -> Result<ObjectId, FlameError> {
        if self.metadata.size == 0 {
            Ok(1)
        } else {
            let len = self.data.metadata()?.len();
            Ok(len / self.metadata.size as u64 + 1)
        }
    }

    fn seek(&mut self, id: ObjectId) -> Result<(), FlameError> {
        let offset = (id - 1) * self.metadata.size as u64;
        self.data.seek(SeekFrom::Start(offset))?;

        tracing::debug!("seek to offset: {}", offset);

        Ok(())
    }

    pub fn debug(&self) -> Result<(), FlameError> {
        tracing::debug!("metadata: {:?}", self.metadata);
        tracing::debug!("subjects: {:?}", self.subjects);

        let data = fs::read(self.data_file_path.to_string_lossy().as_ref())?;
        tracing::debug!("data: {:?}", data);

        Ok(())
    }
}
