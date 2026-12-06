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

//! Named volumes and bounded, checksummed regular-file transfers.
//!
//! Handles use names, so later calls may resolve a replacement with the same name.
//! PUT errors are never retried automatically: a lost response may mean the write
//! committed. GET publishes locally only after a complete, verified response.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::stream;
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde_derive::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::apis::flame::v1 as rpc;
use crate::apis::FlameError;
use crate::client::{Connection, Event, Page, Paging};
use tonic::transport::Channel;

const CHUNK_SIZE: usize = 1024 * 1024;
const VOLUME_ROUTING_HEADER: &str = "x-flame-volume";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeAttributes {
    pub name: String,
    pub driver: String,
    #[serde(default)]
    pub parameters: HashMap<String, String>,
    pub capacity_bytes: Option<u64>,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeState {
    #[default]
    Provisioning,
    Ready,
    Deleting,
    Failed,
}

/// Metadata and a name-based file handle. Creation returns before provisioning finishes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Volume {
    pub id: String,
    pub attributes: VolumeAttributes,
    pub state: VolumeState,
    pub driver_name: Option<String>,
    pub volume_handle: Option<String>,
    pub volume_context: HashMap<String, String>,
    pub capacity_bytes: Option<u64>,
    pub events: Vec<Event>,
    #[serde(skip)]
    cache_channel: Option<Channel>,
}

#[derive(Clone, Debug, Default)]
pub struct VolumeFilter {
    pub names: Vec<String>,
    pub paging: Option<Paging>,
}

impl From<VolumeAttributes> for rpc::VolumeAttributes {
    fn from(value: VolumeAttributes) -> Self {
        Self {
            name: value.name,
            driver: value.driver,
            parameters: value.parameters,
            capacity_bytes: value.capacity_bytes,
            read_only: value.read_only,
        }
    }
}

impl TryFrom<rpc::Volume> for Volume {
    type Error = FlameError;

    fn try_from(value: rpc::Volume) -> Result<Self, FlameError> {
        let attributes = value
            .attributes
            .ok_or_else(|| invalid("missing volume attributes"))?;
        let name = normalize_name(&attributes.name)?;
        let state = match rpc::VolumeState::try_from(value.state) {
            Ok(rpc::VolumeState::Provisioning) => VolumeState::Provisioning,
            Ok(rpc::VolumeState::Ready) => VolumeState::Ready,
            Ok(rpc::VolumeState::Deleting) => VolumeState::Deleting,
            Ok(rpc::VolumeState::Failed) => VolumeState::Failed,
            Err(_) => return Err(invalid("unknown volume state")),
        };
        Ok(Self {
            id: value.id,
            attributes: VolumeAttributes {
                name,
                driver: attributes.driver,
                parameters: attributes.parameters,
                capacity_bytes: attributes.capacity_bytes,
                read_only: attributes.read_only,
            },
            state,
            driver_name: value.driver_name,
            volume_handle: value.volume_handle,
            volume_context: value.volume_context,
            capacity_bytes: value.capacity_bytes,
            events: value
                .events
                .into_iter()
                .map(Event::try_from)
                .collect::<Result<_, _>>()?,
            cache_channel: None,
        })
    }
}

impl Connection {
    fn attach_volume(&self, response: rpc::Volume) -> Result<Volume, FlameError> {
        let mut volume = Volume::try_from(response)?;
        volume.cache_channel = self.cache_channel.clone();
        Ok(volume)
    }

    /// Accept provisioning; inspect the returned state or get_volume to await readiness.
    pub async fn create_volume(&self, attributes: &VolumeAttributes) -> Result<Volume, FlameError> {
        let mut attributes = attributes.clone();
        attributes.name = normalize_name(&attributes.name)?;
        let response = rpc::frontend_client::FrontendClient::new(self.channel.clone())
            .create_volume(rpc::CreateVolumeRequest {
                attributes: Some(attributes.into()),
            })
            .await
            .map_err(rpc_error)?
            .into_inner();
        self.attach_volume(response)
    }

    pub async fn get_volume(&self, name: &str) -> Result<Volume, FlameError> {
        let response = rpc::frontend_client::FrontendClient::new(self.channel.clone())
            .get_volume(rpc::GetVolumeRequest {
                name: normalize_name(name)?,
            })
            .await
            .map_err(rpc_error)?
            .into_inner();
        self.attach_volume(response)
    }

    pub async fn list_volumes(
        &self,
        filter: Option<&VolumeFilter>,
    ) -> Result<Page<Volume>, FlameError> {
        let filter = filter.cloned().unwrap_or_default();
        let response = rpc::frontend_client::FrontendClient::new(self.channel.clone())
            .list_volumes(rpc::ListVolumesRequest {
                names: filter
                    .names
                    .iter()
                    .map(|name| normalize_name(name))
                    .collect::<Result<_, _>>()?,
                paging: filter.paging.map(Into::into),
            })
            .await
            .map_err(rpc_error)?
            .into_inner();
        Page::new(
            response
                .volumes
                .into_iter()
                .map(|value| self.attach_volume(value))
                .collect::<Result<_, _>>()?,
            response.paging,
        )
    }

    /// Accept deletion; GetVolume eventually returns NotFound after backend cleanup.
    pub async fn delete_volume(&self, name: &str) -> Result<(), FlameError> {
        let response = rpc::frontend_client::FrontendClient::new(self.channel.clone())
            .delete_volume(rpc::DeleteVolumeRequest {
                name: normalize_name(name)?,
            })
            .await
            .map_err(rpc_error)?
            .into_inner();
        if response.return_code < 0 {
            return Err(FlameError::Network(response.message.unwrap_or_default()));
        }
        Ok(())
    }
}

impl Volume {
    pub fn name(&self) -> &str {
        &self.attributes.name
    }

    fn cache_channel(&self) -> Result<Channel, FlameError> {
        self.cache_channel
            .clone()
            .ok_or_else(|| invalid("cache configuration not found for this volume handle"))
    }

    /// Upload one regular local file. Use `false` for atomic no-overwrite.
    /// An error can be ambiguous after transmission; this operation never retries.
    pub async fn put_file(
        &self,
        local_path: impl AsRef<Path>,
        path: &str,
        overwrite: bool,
    ) -> Result<(), FlameError> {
        validate_path(path)?;
        let name = normalize_name(self.name())?;
        let local_path = local_path.as_ref().to_owned();
        let (source, size, digest) = tokio::task::spawn_blocking(move || {
            let mut source = open_local_source(&local_path)?;
            let (size, digest) = hash_file(&mut source)?;
            source.seek(SeekFrom::Start(0)).map_err(io_error)?;
            Ok::<_, FlameError>((source, size, digest))
        })
        .await
        .map_err(io_error)??;
        let channel = self.cache_channel()?;
        let header = rpc::PutFileRequest {
            payload: Some(rpc::put_file_request::Payload::Header(
                rpc::VolumeFileHeader {
                    volume_name: name.clone(),
                    path: path.into(),
                    size,
                    sha256: digest.to_vec(),
                },
            )),
            overwrite,
        };
        let progress = Arc::new(Mutex::new(UploadProgress::default()));
        let state = progress.clone();
        let input = stream::unfold(
            (Some(header), tokio::fs::File::from_std(source), state),
            |(header, mut file, state)| async move {
                if let Some(header) = header {
                    return Some((header, (None, file, state)));
                }
                let mut bytes = vec![0; CHUNK_SIZE];
                match file.read(&mut bytes).await {
                    Ok(0) => {
                        state.lock().expect("upload progress lock").complete = true;
                        None
                    }
                    Ok(count) => {
                        bytes.truncate(count);
                        {
                            let mut progress = state.lock().expect("upload progress lock");
                            progress.size += count as u64;
                            progress.digest.update(&bytes);
                        }
                        Some((
                            rpc::PutFileRequest {
                                payload: Some(rpc::put_file_request::Payload::Data(Bytes::from(
                                    bytes,
                                ))),
                                overwrite: false,
                            },
                            (None, file, state),
                        ))
                    }
                    Err(error) => {
                        state.lock().expect("upload progress lock").error = Some(error.to_string());
                        None
                    }
                }
            },
        );
        let request = volume_request(tonic::Request::new(input), &name)?;
        let result = rpc::volume_service_client::VolumeServiceClient::new(channel)
            .put_file(request)
            .await
            .map_err(rpc_error)?
            .into_inner();
        let progress = progress.lock().map_err(io_error)?;
        if let Some(error) = &progress.error {
            return Err(FlameError::Internal(format!(
                "volume upload source: {error}"
            )));
        }
        if !progress.complete
            || progress.size != size
            || progress.digest.clone().finalize().as_slice() != digest
        {
            return Err(invalid("volume upload source changed during transfer"));
        }
        if result.return_code != 0 {
            return Err(FlameError::Network(result.message.unwrap_or_else(|| {
                format!(
                    "volume upload failed with return code {}",
                    result.return_code
                )
            })));
        }
        Ok(())
    }

    /// Download one regular file and publish it atomically after integrity checks.
    /// Failure or cancellation leaves an existing destination untouched.
    pub async fn get_file(
        &self,
        path: &str,
        local_path: impl AsRef<Path>,
        overwrite: bool,
    ) -> Result<(), FlameError> {
        validate_path(path)?;
        let name = normalize_name(self.name())?;
        let target = LocalTarget::new(local_path.as_ref(), overwrite)?;
        let channel = self.cache_channel()?;
        let mut responses = rpc::volume_service_client::VolumeServiceClient::new(channel)
            .get_file(volume_request(
                tonic::Request::new(rpc::GetFileRequest {
                    volume_name: name.clone(),
                    path: path.into(),
                }),
                &name,
            )?)
            .await
            .map_err(rpc_error)?
            .into_inner();
        let first = responses
            .message()
            .await
            .map_err(rpc_error)?
            .ok_or_else(|| invalid("missing volume file header"))?;
        let Some(rpc::get_file_response::Payload::Header(header)) = first.payload else {
            return Err(invalid("volume file header must be first"));
        };
        validate_header(&header, &name, path)?;
        let mut output = tokio::fs::File::from_std(target.open()?);
        let mut size = 0u64;
        let mut digest = Sha256::new();
        while let Some(message) = responses.message().await.map_err(rpc_error)? {
            let Some(rpc::get_file_response::Payload::Data(data)) = message.payload else {
                return Err(invalid("duplicate or missing volume file header"));
            };
            if data.len() > CHUNK_SIZE {
                return Err(invalid("volume chunk exceeds 1 MiB"));
            }
            size = size
                .checked_add(data.len() as u64)
                .ok_or_else(|| invalid("volume file size overflow"))?;
            if size > header.size {
                return Err(invalid("volume file exceeds declared size"));
            }
            digest.update(&data);
            output.write_all(&data).await.map_err(io_error)?;
        }
        if size != header.size || digest.finalize().as_slice() != header.sha256 {
            return Err(invalid("volume download size or SHA-256 mismatch"));
        }
        output.sync_all().await.map_err(io_error)?;
        {
            let _closed = output.into_std().await;
        }
        target.publish(overwrite)?;
        Ok(())
    }
}

#[derive(Default)]
struct UploadProgress {
    size: u64,
    digest: Sha256,
    complete: bool,
    error: Option<String>,
}

// A gateway may use this canonical name for affinity. The protobuf body
// remains authoritative for resource resolution and authorization.
fn volume_request<T>(
    mut request: tonic::Request<T>,
    name: &str,
) -> Result<tonic::Request<T>, FlameError> {
    request
        .metadata_mut()
        .insert(VOLUME_ROUTING_HEADER, name.parse().map_err(io_error)?);
    Ok(request)
}

fn validate_header(
    header: &rpc::VolumeFileHeader,
    name: &str,
    path: &str,
) -> Result<(), FlameError> {
    if header.volume_name != name || header.path != path || header.sha256.len() != 32 {
        return Err(invalid("invalid volume file header"));
    }
    Ok(())
}

fn normalize_name(name: &str) -> Result<String, FlameError> {
    if name.is_empty()
        || name.len() > 250
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(invalid("invalid volume name"));
    }
    Ok(name.to_ascii_lowercase())
}

fn validate_path(path: &str) -> Result<(), FlameError> {
    if path.is_empty()
        || path.contains('\0')
        || path.contains('\\')
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(invalid(
            "volume path must be relative without empty, dot or parent components",
        ));
    }
    Ok(())
}

fn hash_file(file: &mut std::fs::File) -> Result<(u64, [u8; 32]), FlameError> {
    let mut buffer = vec![0; CHUNK_SIZE];
    let mut digest = Sha256::new();
    let mut size = 0u64;
    loop {
        let count = file.read(&mut buffer).map_err(io_error)?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| invalid("volume file size overflow"))?;
        digest.update(&buffer[..count]);
    }
    Ok((size, digest.finalize().into()))
}

// Open each ancestor relative to a pinned directory descriptor, never following
// symlinks. Both local publication and cleanup stay relative to that descriptor.
fn local_parent(path: &Path) -> Result<(std::fs::File, OsString), FlameError> {
    let name = path
        .file_name()
        .ok_or_else(|| invalid("local file path needs a filename"))?
        .to_owned();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut directory: std::fs::File = fs::open(
        if path.is_absolute() { "/" } else { "." },
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io_error)?
    .into();
    for component in parent.components() {
        let component = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(value) => value,
            Component::ParentDir => std::ffi::OsStr::new(".."),
            Component::Prefix(_) => return Err(invalid("unsupported local path prefix")),
        };
        directory = fs::openat(
            &directory,
            component,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?
        .into();
    }
    Ok((directory, name))
}

fn open_local_source(path: &Path) -> Result<std::fs::File, FlameError> {
    let (parent, name) = local_parent(path)?;
    let file: std::fs::File = fs::openat(
        &parent,
        &name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io_error)?
    .into();
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(invalid("local source must be a regular file"));
    }
    Ok(file)
}

struct LocalTarget {
    parent: std::fs::File,
    name: OsString,
    temporary: OsString,
    file: std::fs::File,
}

impl LocalTarget {
    fn new(path: &Path, overwrite: bool) -> Result<Self, FlameError> {
        let (parent, name) = local_parent(path)?;
        check_target(&parent, &name, overwrite)?;
        let temporary: OsString = format!(".flame-volume-{}.tmp", uuid::Uuid::new_v4()).into();
        let file = fs::openat(
            &parent,
            &temporary,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(io_error)?
        .into();
        Ok(Self {
            parent,
            name,
            temporary,
            file,
        })
    }

    fn open(&self) -> Result<std::fs::File, FlameError> {
        self.file.try_clone().map_err(io_error)
    }

    fn publish(self, overwrite: bool) -> Result<(), FlameError> {
        check_target(&self.parent, &self.name, overwrite)?;
        if overwrite {
            fs::renameat(&self.parent, &self.temporary, &self.parent, &self.name)
                .map_err(io_error)?;
        } else {
            // linkat atomically refuses an existing destination, unlike a
            // check followed by ordinary rename. Drop removes our temp link.
            fs::linkat(
                &self.parent,
                &self.temporary,
                &self.parent,
                &self.name,
                AtFlags::empty(),
            )
            .map_err(io_error)?;
        }
        Ok(())
    }
}

impl Drop for LocalTarget {
    fn drop(&mut self) {
        let _ = fs::unlinkat(&self.parent, &self.temporary, AtFlags::empty());
    }
}

fn check_target(
    parent: &std::fs::File,
    name: &OsString,
    overwrite: bool,
) -> Result<(), FlameError> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            if fs::FileType::from_raw_mode(stat.st_mode) != fs::FileType::RegularFile {
                return Err(invalid("local destination must be a regular file"));
            }
            if !overwrite {
                return Err(invalid("local destination already exists"));
            }
            Ok(())
        }
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn rpc_error(status: tonic::Status) -> FlameError {
    if status.code() == tonic::Code::NotFound {
        FlameError::NotFound(status.message().into())
    } else {
        FlameError::Network(format!("{}: {}", status.code(), status.message()))
    }
}

fn invalid(message: &str) -> FlameError {
    FlameError::InvalidConfig(message.into())
}
fn io_error(error: impl std::fmt::Display) -> FlameError {
    FlameError::Internal(error.to_string())
}

#[cfg(test)]
mod tests;
