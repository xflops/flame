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

//! Volume file access and replica-local publications, independent of sessions.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use common::apis::{normalize_volume_name, Volume, VolumeState};
use common::ctx::FlameCache;
use common::volumes::{self, Publication, VolumeManager};
use common::FlameError;
use futures::{Stream, StreamExt};
use rpc::flame::v1::{
    get_file_response, put_file_request, GetFileRequest, GetFileResponse, PutFileRequest,
};
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use crate::metadata::Metadata;

mod files;
pub(crate) mod grpc;
#[cfg(test)]
mod tests;

pub(super) type ResponseStream =
    Pin<Box<dyn Stream<Item = Result<GetFileResponse, Status>> + Send>>;

/// Volume publications and file transfers using the shared metadata client.
/// CSI publication and durable cleanup are implemented by the common manager.
pub(crate) struct VolumeCache {
    publisher: Option<VolumeManager>,
    drivers: HashSet<String>,
    metadata: Arc<dyn Metadata>,
    // Arc identity distinguishes a new publication from a delayed GC snapshot.
    // None retains uncertain cleanup intent until unpublish succeeds.
    mounts: Mutex<HashMap<String, Arc<Option<Publication>>>>,
}

impl VolumeCache {
    pub(crate) async fn new(
        cache: &FlameCache,
        metadata: Arc<dyn Metadata>,
    ) -> Result<Arc<Self>, FlameError> {
        let root = volumes::root().join("cache");
        let cache = Self::prepare(&root, cache.volumes.clone(), metadata).await?;
        // Finish previous-process publication cleanup before serving requests.
        if let Some(publisher) = &cache.publisher {
            publisher.cleanup(|_| async { Ok(()) }).await?;
        }
        Ok(Arc::new(cache))
    }

    async fn prepare(
        root: &Path,
        endpoints: HashMap<String, String>,
        metadata: Arc<dyn Metadata>,
    ) -> Result<Self, FlameError> {
        let drivers = endpoints.keys().cloned().collect();
        // Volume-free servers do not require privileges or a new mount directory.
        if endpoints.is_empty() && !root.try_exists().map_err(storage)? {
            return Ok(Self {
                publisher: None,
                drivers,
                metadata,
                mounts: Mutex::new(HashMap::new()),
            });
        }
        #[cfg(not(unix))]
        return Err(FlameError::InvalidConfig(
            "cache volume mounts require Unix".into(),
        ));
        let publisher = VolumeManager::prepare(root, &endpoints).await?;
        Ok(Self {
            publisher: Some(publisher),
            drivers,
            metadata,
            mounts: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) async fn upload<S>(self: &Arc<Self>, mut stream: S) -> Result<(), Status>
    where
        S: Stream<Item = Result<PutFileRequest, Status>> + Unpin,
    {
        let first =
            stream.next().await.transpose()?.ok_or_else(|| {
                Status::invalid_argument("file upload requires an initial header")
            })?;
        let Some(put_file_request::Payload::Header(header)) = first.payload else {
            return Err(Status::invalid_argument(
                "the first upload message must be a header",
            ));
        };
        let overwrite = first.overwrite;
        files::validate_header(&header)?;
        let volume = self.metadata.get_volume(&header.volume_name).await?;
        let publication = self.acquire(volume).await?;
        if publication.mount.read_only {
            return Err(Status::permission_denied("volume is read-only"));
        }
        let worker = {
            let (tx, mut rx) = mpsc::channel(2);
            let worker = tokio::task::spawn_blocking(move || {
                let mut file =
                    files::Upload::new(publication.source().map_err(Status::from)?, header)?;
                while let Some(message) = rx.blocking_recv() {
                    match message {
                        UploadMessage::Request(Ok(request)) => {
                            if request.overwrite {
                                return Err(Status::invalid_argument(
                                    "overwrite is only permitted on the initial header",
                                ));
                            }
                            match request.payload {
                                Some(put_file_request::Payload::Data(data)) => file.write(&data)?,
                                _ => {
                                    return Err(Status::invalid_argument(
                                        "expected a file data chunk",
                                    ))
                                }
                            }
                        }
                        UploadMessage::Request(Err(error)) => return Err(error),
                        UploadMessage::Finish => return file.finish(overwrite),
                    }
                }
                // Reaching the declared size alone never commits a cancelled RPC.
                Err(Status::cancelled(
                    "upload ended before successful request EOF",
                ))
            });
            loop {
                let message = match stream.next().await {
                    Some(request) => UploadMessage::Request(request),
                    None => UploadMessage::Finish,
                };
                let finished = matches!(
                    message,
                    UploadMessage::Finish | UploadMessage::Request(Err(_))
                );
                if tx.send(message).await.is_err() || finished {
                    break;
                }
            }
            worker
        };
        worker
            .await
            .map_err(|_| Status::internal("upload I/O worker failed"))?
    }

    pub(crate) async fn download(
        self: &Arc<Self>,
        mut request: GetFileRequest,
    ) -> Result<ResponseStream, Status> {
        files::validate_path(&request.path)?;
        request.volume_name = normalize_volume_name(&request.volume_name).map_err(Status::from)?;
        let volume = self.metadata.get_volume(&request.volume_name).await?;
        let publication = self.acquire(volume).await?;
        let (tx, rx) = mpsc::channel(2);
        let _worker = tokio::task::spawn_blocking(move || {
            let result = (|| {
                let mut file = files::open_download(
                    publication.source().map_err(Status::from)?,
                    &request.path,
                )?;
                let header =
                    files::download_header(&mut file, request.volume_name, request.path, || {
                        tx.is_closed()
                    })?;
                if tx
                    .blocking_send(Ok(GetFileResponse {
                        payload: Some(get_file_response::Payload::Header(header)),
                    }))
                    .is_err()
                {
                    return Ok(());
                }
                loop {
                    if tx.is_closed() {
                        return Ok(());
                    }
                    let mut buffer = vec![0; files::CHUNK_SIZE];
                    let length = files::read(&mut file, &mut buffer)?;
                    if length == 0 {
                        return Ok(());
                    }
                    buffer.truncate(length);
                    if tx
                        .blocking_send(Ok(GetFileResponse {
                            payload: Some(get_file_response::Payload::Data(buffer.into())),
                        }))
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            })();
            if let Err(error) = result {
                let _ = tx.blocking_send(Err(error));
            }
        });
        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    /// Validate and publish the resolved volume before file access.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        mut volume: Volume,
    ) -> Result<Publication, Status> {
        volume.validate().map_err(Status::from)?;
        uuid::Uuid::parse_str(&volume.id)
            .map_err(|_| Status::data_loss("invalid volume identity"))?;
        if volume.state != VolumeState::Ready {
            return Err(Status::failed_precondition("volume is not ready"));
        }
        if !self.drivers.contains(&volume.attributes.driver) {
            return Err(Status::failed_precondition(
                "volume driver is not configured on this cache",
            ));
        }
        volume.events.clear();
        let cache = self.clone();
        // A cancelled request cannot abandon a Node RPC while GC cleans its intent.
        tokio::spawn(async move { cache.publish(volume).await })
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .map_err(Status::from)
    }

    async fn publish(&self, volume: Volume) -> Result<Publication, FlameError> {
        let publisher = self
            .publisher
            .as_ref()
            .ok_or_else(|| FlameError::InvalidConfig("cache volumes are not configured".into()))?;
        let mut mounts = self.mounts.lock().await;
        let mount = mounts
            .entry(volume.id.clone())
            .or_insert_with(|| Arc::new(None));
        if let Some(previous) = mount.as_ref() {
            if previous.volume.attributes != volume.attributes
                || previous.volume.driver_name != volume.driver_name
                || previous.volume.volume_handle != volume.volume_handle
                || previous.volume.volume_context != volume.volume_context
            {
                return Err(FlameError::InvalidState(
                    "published volume identity changed".into(),
                ));
            }
            return Ok(previous.clone());
        }
        // An earlier unpublish may have committed before returning an error.
        publisher.unpublish(&volume.id).await?;
        let publication = publisher.publish_local(&volume.id, &volume).await?;
        *mount = Arc::new(Some(publication.clone()));
        Ok(publication)
    }

    pub(crate) async fn publications(&self) -> HashMap<String, Arc<Option<Publication>>> {
        self.mounts.lock().await.clone()
    }

    /// Remove only the publication observed by GC, preserving a newer incarnation.
    pub(crate) async fn unpublish(
        &self,
        id: &str,
        expected: &Arc<Option<Publication>>,
    ) -> Result<(), FlameError> {
        let Some(publisher) = &self.publisher else {
            return Ok(());
        };
        let mut mounts = self.mounts.lock().await;
        let Some(mount) = mounts.get_mut(id) else {
            return Ok(());
        };
        if !Arc::ptr_eq(mount, expected) {
            return Ok(());
        }
        // A lost unpublish reply must not leave a target available to new requests.
        *mount = Arc::new(None);
        publisher.unpublish(id).await?;
        mounts.remove(id);
        Ok(())
    }
}

enum UploadMessage {
    Request(Result<PutFileRequest, Status>),
    Finish,
}

fn storage(error: impl std::fmt::Display) -> FlameError {
    FlameError::Storage(format!("cache volume publication: {error}"))
}
