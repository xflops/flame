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

use super::super::files;
use super::*;
use futures::{stream, StreamExt};
use rpc::flame::v1::{get_file_response, put_file_request, VolumeFileHeader};
use sha2::{Digest, Sha256};

fn header(data: &[u8]) -> VolumeFileHeader {
    VolumeFileHeader {
        volume_name: "workspace".into(),
        path: "data".into(),
        size: data.len() as u64,
        sha256: Sha256::digest(data).to_vec(),
    }
}

fn upload_header(data: &[u8], overwrite: bool) -> Result<PutFileRequest, Status> {
    Ok(PutFileRequest {
        payload: Some(put_file_request::Payload::Header(header(data))),
        overwrite,
    })
}

fn chunk(data: &[u8]) -> Result<PutFileRequest, Status> {
    Ok(PutFileRequest {
        payload: Some(put_file_request::Payload::Data(data.to_vec().into())),
        overwrite: false,
    })
}

fn volume(name: &str) -> common::apis::Volume {
    use common::apis::{Volume, VolumeAttributes, VolumeState};
    let readonly = name == "readonly";
    let mut volume = Volume::new(VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: std::collections::HashMap::new(),
        capacity_bytes: None,
        read_only: readonly,
    });
    volume.id = if readonly {
        "00000000-0000-4000-8000-000000000002"
    } else {
        "00000000-0000-4000-8000-000000000001"
    }
    .into();
    volume.state = VolumeState::Ready;
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some(format!("{name}-backend"));
    volume
}

async fn manager(root: &std::path::Path) -> Arc<VolumeCache> {
    manager_with_metadata(root, Arc::new(FrontendStub::new())).await
}

async fn manager_with_metadata(
    root: &std::path::Path,
    metadata: Arc<dyn crate::metadata::Metadata>,
) -> Arc<VolumeCache> {
    use common::apis::Volume;
    use common::volumes::Node;
    use common::FlameError;
    use std::collections::HashMap;
    use std::path::Path;

    struct LocalNode;
    #[async_trait::async_trait]
    impl Node for LocalNode {
        async fn publish(
            &self,
            volume: &Volume,
            target: &Path,
            read_only: bool,
        ) -> Result<(), FlameError> {
            assert_eq!(read_only, volume.attributes.read_only);
            std::fs::create_dir_all(target)
                .map_err(|error| FlameError::Storage(error.to_string()))?;
            if read_only {
                std::fs::write(target.join("data"), b"readable")
                    .map_err(|error| FlameError::Storage(error.to_string()))?;
            }
            Ok(())
        }
        async fn unpublish(&self, _volume: &Volume, _target: &Path) -> Result<(), FlameError> {
            Ok(())
        }
    }
    let mut manager = super::super::VolumeCache::prepare(
        root,
        HashMap::from([("nfs".into(), "unix:///unused/csi.sock".into())]),
        metadata,
    )
    .await
    .unwrap();
    manager.publisher = Some(
        manager
            .publisher
            .take()
            .unwrap()
            .with_node("unix:///unused/csi.sock", Arc::new(LocalNode))
            .unwrap(),
    );
    Arc::new(manager)
}

#[tokio::test]
async fn upload_rejects_invalid_envelopes_and_incomplete_payloads() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path()).await;
    let root = manager
        .acquire(volume("workspace"))
        .await
        .unwrap()
        .source()
        .unwrap()
        .to_path_buf();
    let target = root.join("data");
    std::fs::write(&target, b"old").unwrap();
    for messages in [
        vec![],
        vec![chunk(b"n")],
        vec![chunk(b"n"), Err(Status::unavailable("request interrupted"))],
        vec![chunk(b"n"), upload_header(b"new", false)],
        vec![chunk(b"new+")],
        vec![chunk(b"bad")],
        vec![Ok(PutFileRequest {
            payload: Some(put_file_request::Payload::Data(b"new".to_vec().into())),
            overwrite: true,
        })],
        vec![Ok(PutFileRequest {
            payload: None,
            overwrite: false,
        })],
    ] {
        let input = stream::iter([upload_header(b"new", true)]).chain(stream::iter(messages));
        assert!(manager.upload(input).await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn upload_commits_verified_payload_without_request_eof() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path()).await;
    let root = manager
        .acquire(volume("workspace"))
        .await
        .unwrap()
        .source()
        .unwrap()
        .to_path_buf();
    for data in [b"".as_slice(), b"new".as_slice()] {
        let mut messages = vec![upload_header(data, true)];
        if !data.is_empty() {
            messages.push(chunk(data));
        }
        let input = stream::iter(messages).chain(stream::pending());
        tokio::time::timeout(std::time::Duration::from_secs(2), manager.upload(input))
            .await
            .expect("verified upload must finish while the request stream stays open")
            .unwrap();
        assert_eq!(std::fs::read(root.join("data")).unwrap(), data);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn cancelling_partial_upload_preserves_destination_and_cleans_staging() {
    let directory = tempfile::tempdir().unwrap();
    let root;
    {
        let manager = manager(directory.path()).await;
        root = manager
            .acquire(volume("workspace"))
            .await
            .unwrap()
            .source()
            .unwrap()
            .to_path_buf();
        std::fs::write(root.join("data"), b"old").unwrap();
        let input =
            stream::iter([upload_header(b"new", true), chunk(b"n")]).chain(stream::pending());
        let uploading = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.upload(input).await })
        };
        let partial_payload_staged = || {
            std::fs::read_dir(&root).unwrap().any(|entry| {
                std::fs::read(entry.unwrap().path().join("data")).is_ok_and(|data| data == b"n")
            })
        };
        for _ in 0..200 {
            if partial_payload_staged() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(partial_payload_staged());
        uploading.abort();
        assert!(uploading.await.unwrap_err().is_cancelled());
    }
    for _ in 0..200 {
        if std::fs::read_dir(&root).unwrap().count() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(std::fs::read(root.join("data")).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
}

#[tokio::test]
async fn tonic_upload_completes_at_declared_size_and_cleans_cancelled_partial_uploads() {
    use rpc::flame::v1::volume_service_client::VolumeServiceClient;
    use rpc::flame::v1::volume_service_server::VolumeServiceServer;
    use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};

    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path()).await;
    let root = manager
        .acquire(volume("workspace"))
        .await
        .unwrap()
        .source()
        .unwrap()
        .to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(VolumeServiceServer::new(GrpcVolumeServer::new(manager)))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let client = VolumeServiceClient::connect(format!("http://{address}"))
        .await
        .unwrap();

    for data in [vec![], b"new".to_vec(), vec![7; files::CHUNK_SIZE + 11]] {
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        sender
            .send(upload_header(&data, true).unwrap())
            .await
            .unwrap();
        let uploading = {
            let mut client = client.clone();
            tokio::spawn(async move { client.put_file(ReceiverStream::new(receiver)).await })
        };
        for part in data.chunks(files::CHUNK_SIZE) {
            sender.send(chunk(part).unwrap()).await.unwrap();
        }
        // Keep the sender alive: successful completion depends on the declared
        // size and checksum, including a header-only empty file, rather than EOF.
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), uploading)
            .await
            .expect("complete request must return success without request EOF")
            .unwrap()
            .unwrap()
            .into_inner();
        assert_eq!(result.return_code, 0);
        assert_eq!(std::fs::read(root.join("data")).unwrap(), data);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    std::fs::write(root.join("data"), b"old").unwrap();
    let (sender, receiver) = tokio::sync::mpsc::channel(2);
    sender
        .send(upload_header(b"new", true).unwrap())
        .await
        .unwrap();
    sender.send(chunk(b"n").unwrap()).await.unwrap();
    let uploading = {
        let mut client = client;
        tokio::spawn(async move { client.put_file(ReceiverStream::new(receiver)).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if std::fs::read_dir(&root).unwrap().any(|entry| {
                std::fs::read(entry.unwrap().path().join("data")).is_ok_and(|data| data == b"n")
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("partial payload must reach the worker before cancellation");
    uploading.abort();
    assert!(uploading.await.unwrap_err().is_cancelled());
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while std::fs::read_dir(&root).unwrap().count() != 1 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancelled partial request must remove private staging");
    assert_eq!(std::fs::read(root.join("data")).unwrap(), b"old");
    assert!(sender.is_closed());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn download_streams_a_header_then_bounded_binary_chunks() {
    let directory = tempfile::tempdir().unwrap();
    let manager = manager(directory.path()).await;
    let root = manager
        .acquire(volume("workspace"))
        .await
        .unwrap()
        .source()
        .unwrap()
        .to_path_buf();
    for data in [vec![], vec![0, 255, 1], vec![7; files::CHUNK_SIZE * 3 + 19]] {
        std::fs::write(root.join("data"), &data).unwrap();
        let mut responses = manager
            .download(GetFileRequest {
                volume_name: "workspace".into(),
                path: "data".into(),
            })
            .await
            .unwrap();
        assert_eq!(
            responses.next().await.unwrap().unwrap().payload,
            Some(get_file_response::Payload::Header(header(&data)))
        );
        let mut received = Vec::new();
        while let Some(response) = responses.next().await {
            let Some(get_file_response::Payload::Data(chunk)) = response.unwrap().payload else {
                panic!("expected data");
            };
            assert!(chunk.len() <= files::CHUNK_SIZE);
            received.extend(chunk);
        }
        assert_eq!(received, data);
    }
}

#[derive(Clone)]
struct FrontendStub {
    volumes: Arc<std::sync::RwLock<std::collections::HashMap<String, common::apis::Volume>>>,
    lookups: Arc<std::sync::Mutex<Vec<String>>>,
}

impl FrontendStub {
    fn new() -> Self {
        Self {
            volumes: Arc::new(std::sync::RwLock::new(std::collections::HashMap::from([
                ("workspace".into(), volume("workspace")),
                ("readonly".into(), volume("readonly")),
            ]))),
            lookups: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
}

#[async_trait::async_trait]
impl crate::metadata::Metadata for FrontendStub {
    async fn list_volumes(
        &self,
        _: rpc::flame::v1::ListVolumesRequest,
    ) -> Result<rpc::flame::v1::VolumeList, tonic::Status> {
        Err(tonic::Status::unimplemented("test does not list volumes"))
    }

    async fn get_volume(&self, name: &str) -> Result<common::apis::Volume, Status> {
        self.lookups.lock().unwrap().push(name.to_string());
        self.volumes
            .read()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| Status::not_found("volume"))
    }

    async fn list_applications(
        &self,
        _: rpc::flame::v1::ListApplicationsRequest,
    ) -> Result<rpc::flame::v1::ApplicationList, Status> {
        unreachable!("file transfers do not list applications")
    }

    async fn list_sessions(
        &self,
        _: rpc::flame::v1::ListSessionsRequest,
    ) -> Result<rpc::flame::v1::SessionList, Status> {
        unreachable!("file transfers do not list sessions")
    }
}

impl tonic::server::NamedService for FrontendStub {
    const NAME: &'static str = "flame.v1.Frontend";
}

impl tonic::server::UnaryService<rpc::flame::v1::GetVolumeRequest> for FrontendStub {
    type Response = rpc::flame::v1::Volume;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, Status>>;

    fn call(&mut self, request: tonic::Request<rpc::flame::v1::GetVolumeRequest>) -> Self::Future {
        let name = request.into_inner().name;
        self.lookups.lock().unwrap().push(name.clone());
        let result = self
            .volumes
            .read()
            .unwrap()
            .get(&name)
            .map(|volume| tonic::Response::new(volume.into()))
            .ok_or_else(|| Status::not_found("volume"));
        std::future::ready(result)
    }
}

impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>> for FrontendStub {
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        assert_eq!(request.uri().path(), "/flame.v1.Frontend/GetVolume");
        let method = self.clone();
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default());
            Ok(grpc.unary(method, request).await)
        })
    }
}

#[tokio::test]
async fn tonic_file_service_rejects_invalid_streams_and_roundtrips_verified_files() {
    use rpc::flame::v1::volume_service_client::VolumeServiceClient;
    use rpc::flame::v1::volume_service_server::VolumeServiceServer;
    use tokio_stream::wrappers::TcpListenerStream;

    let directory = tempfile::tempdir().unwrap();
    let frontend = FrontendStub::new();
    let frontend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let frontend_address = frontend_listener.local_addr().unwrap();
    let frontend_server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(frontend.clone())
            .serve_with_incoming(TcpListenerStream::new(frontend_listener)),
    );
    let metadata = crate::metadata::connect(&common::ctx::FlameCluster {
        endpoint: format!("http://{frontend_address}"),
        ..Default::default()
    })
    .unwrap();
    let manager = manager_with_metadata(directory.path(), metadata).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(VolumeServiceServer::new(GrpcVolumeServer::new(manager)))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let mut client = VolumeServiceClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let request = |data: &[u8], overwrite| {
        let mut header = header(data);
        header.volume_name = "WorkSpace".into();
        PutFileRequest {
            payload: Some(put_file_request::Payload::Header(header)),
            overwrite,
        }
    };

    assert_eq!(
        client
            .put_file(stream::iter(Vec::<PutFileRequest>::new()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        client
            .put_file(stream::iter([chunk(b"bad").unwrap()]))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );
    let mut readonly_header = header(b"changed");
    readonly_header.volume_name = "readonly".into();
    assert_eq!(
        client
            .put_file(stream::iter([
                PutFileRequest {
                    payload: Some(put_file_request::Payload::Header(readonly_header)),
                    overwrite: true,
                },
                chunk(b"changed").unwrap(),
            ]))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let mut received = client
        .get_file(GetFileRequest {
            volume_name: "readonly".into(),
            path: "data".into(),
        })
        .await
        .unwrap()
        .into_inner();
    let mut expected_header = header(b"readable");
    expected_header.volume_name = "readonly".into();
    assert_eq!(
        received.message().await.unwrap().unwrap().payload,
        Some(get_file_response::Payload::Header(expected_header))
    );
    assert_eq!(
        received.message().await.unwrap().unwrap().payload,
        Some(get_file_response::Payload::Data(
            b"readable".to_vec().into()
        ))
    );
    assert!(received.message().await.unwrap().is_none());
    for data in [vec![], vec![0, 255, 1], vec![7; files::CHUNK_SIZE + 11]] {
        let mut requests = vec![request(&data, true)];
        requests.extend(
            data.chunks(files::CHUNK_SIZE)
                .map(|part| chunk(part).unwrap()),
        );
        let result = client
            .put_file(stream::iter(requests))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(result.return_code, 0);
        assert!(result.message.is_none());
        let mut received = client
            .get_file(GetFileRequest {
                volume_name: "WORKSPACE".into(),
                path: "data".into(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            received.message().await.unwrap().unwrap().payload,
            Some(get_file_response::Payload::Header(header(&data)))
        );
        let mut bytes = Vec::new();
        while let Some(message) = received.message().await.unwrap() {
            let Some(get_file_response::Payload::Data(part)) = message.payload else {
                panic!("expected data")
            };
            bytes.extend(part);
        }
        assert_eq!(bytes, data);
    }
    let mut corrupt = request(b"new", true);
    if let Some(put_file_request::Payload::Header(header)) = &mut corrupt.payload {
        header.sha256 = vec![0; 32];
    }
    assert_eq!(
        client
            .put_file(stream::iter([corrupt, chunk(b"new").unwrap()]))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::DataLoss
    );
    assert_eq!(
        client
            .put_file(stream::iter([
                request(b"new", false),
                chunk(b"new").unwrap()
            ]))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::AlreadyExists
    );
    assert_eq!(
        client
            .get_file(GetFileRequest {
                volume_name: "missing".into(),
                path: "data".into()
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    // Mounted publications still require current frontend authority on every request.
    frontend.volumes.write().unwrap().remove("workspace");
    assert_eq!(
        client
            .get_file(GetFileRequest {
                volume_name: "WorkSpace".into(),
                path: "data".into(),
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    assert_eq!(
        client
            .put_file(stream::iter([
                request(b"new", true),
                chunk(b"new").unwrap()
            ]))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    frontend
        .volumes
        .write()
        .unwrap()
        .insert("workspace".into(), volume("other"));
    assert_eq!(
        client
            .get_file(GetFileRequest {
                volume_name: "workspace".into(),
                path: "data".into(),
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::DataLoss
    );
    assert!(frontend
        .lookups
        .lock()
        .unwrap()
        .iter()
        .all(|name| name == &name.to_ascii_lowercase()));
    frontend_server.abort();
    assert!(frontend_server.await.unwrap_err().is_cancelled());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
