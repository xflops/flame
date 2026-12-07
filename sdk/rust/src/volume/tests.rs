use super::*;
use crate::apis::FlameClientCache;

#[test]
fn volume_routing_retains_existing_proxy_metadata() {
    let mut request = tonic::Request::new(());
    request.metadata_mut().insert(
        "x-flame-object-cache",
        "origin.example:9090".parse().unwrap(),
    );
    let request = volume_request(request, "data").unwrap();
    assert_eq!(request.metadata().get("x-flame-volume").unwrap(), "data");
    assert_eq!(
        request.metadata().get("x-flame-object-cache").unwrap(),
        "origin.example:9090"
    );
}

#[test]
fn remote_paths_are_relative_and_names_are_canonical() {
    assert_eq!(normalize_name("Work.Space").unwrap(), "work.space");
    for name in ["", "../data", "bad/name", "_data", "ümlaut"] {
        assert!(normalize_name(name).is_err(), "{name}");
    }
    for path in [
        "",
        "/file",
        ".",
        "..",
        "a/../file",
        "a/./file",
        "a//file",
        "a/",
        "a\0b",
        "a\\b",
    ] {
        assert!(validate_path(path).is_err(), "{path:?}");
    }
    validate_path("dir/file.bin").unwrap();
}

#[test]
fn local_publication_preserves_existing_files_and_rejects_symlinks() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let destination = root.join("output");
    std::fs::write(&destination, b"existing").unwrap();
    assert!(LocalTarget::new(&destination, false).is_err());
    let target = LocalTarget::new(&destination, true).unwrap();
    {
        use std::io::Write;
        target.open().unwrap().write_all(b"replacement").unwrap();
    }
    assert_eq!(std::fs::read(&destination).unwrap(), b"existing");
    target.publish(true).unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"replacement");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&destination, root.join("link")).unwrap();
        assert!(open_local_source(&root.join("link")).is_err());
        assert!(LocalTarget::new(&root.join("link"), true).is_err());
        std::os::unix::fs::symlink(&root, root.join("parent-link")).unwrap();
        assert!(open_local_source(&root.join("parent-link/output")).is_err());
        assert!(LocalTarget::new(&root.join("parent-link/new"), true).is_err());
    }
}

#[test]
fn no_overwrite_is_atomic_when_destination_appears_after_preparation() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let destination = root.join("output");
    let target = LocalTarget::new(&destination, false).unwrap();
    {
        use std::io::Write;
        target.open().unwrap().write_all(b"download").unwrap();
    }
    std::fs::write(&destination, b"concurrent").unwrap();
    assert!(target.publish(false).is_err());
    assert_eq!(std::fs::read(&destination).unwrap(), b"concurrent");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
}

#[derive(Clone)]
struct FileServer {
    messages: Arc<Mutex<Vec<rpc::PutFileRequest>>>,
    response: Arc<Vec<Result<rpc::GetFileResponse, tonic::Status>>>,
    put_error: bool,
    put_result: rpc::Result,
    stall: bool,
}

#[tonic::async_trait]
impl rpc::volume_service_server::VolumeService for FileServer {
    async fn put_file(
        &self,
        request: tonic::Request<tonic::Streaming<rpc::PutFileRequest>>,
    ) -> Result<tonic::Response<rpc::Result>, tonic::Status> {
        let route = request
            .metadata()
            .get("x-flame-volume")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let mut input = request.into_inner();
        let mut expected = None;
        let mut received = 0;
        while let Some(message) = input.message().await? {
            if let Some(rpc::put_file_request::Payload::Header(header)) = &message.payload {
                assert_eq!(route, "data");
                assert_eq!(route, header.volume_name);
                expected = Some(header.size);
            } else if let Some(rpc::put_file_request::Payload::Data(data)) = &message.payload {
                received += data.len() as u64;
            }
            self.messages.lock().unwrap().push(message);
            if expected == Some(received) {
                // A valid upload can be acknowledged without request EOF.
                break;
            }
        }
        if self.put_error {
            Err(tonic::Status::unavailable("lost response after commit"))
        } else {
            Ok(tonic::Response::new(self.put_result.clone()))
        }
    }

    type GetFileStream = std::pin::Pin<
        Box<dyn futures::Stream<Item = Result<rpc::GetFileResponse, tonic::Status>> + Send>,
    >;
    async fn get_file(
        &self,
        request: tonic::Request<rpc::GetFileRequest>,
    ) -> Result<tonic::Response<Self::GetFileStream>, tonic::Status> {
        let route = request
            .metadata()
            .get("x-flame-volume")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let request = request.into_inner();
        assert_eq!(route, "data");
        assert_eq!(route, request.volume_name);
        assert_eq!(request.volume_name, "data");
        assert_eq!(request.path, "file.bin");
        use futures::StreamExt;
        let output = stream::iter(self.response.as_ref().clone());
        let output: Self::GetFileStream = if self.stall {
            Box::pin(output.chain(stream::pending()))
        } else {
            Box::pin(output)
        };
        Ok(tonic::Response::new(output))
    }
}

fn response(data: &[u8]) -> Vec<Result<rpc::GetFileResponse, tonic::Status>> {
    let mut messages = vec![Ok(rpc::GetFileResponse {
        payload: Some(rpc::get_file_response::Payload::Header(
            rpc::VolumeFileHeader {
                volume_name: "data".into(),
                path: "file.bin".into(),
                size: data.len() as u64,
                sha256: Sha256::digest(data).to_vec(),
            },
        )),
    })];
    for chunk in data.chunks(CHUNK_SIZE) {
        messages.push(Ok(rpc::GetFileResponse {
            payload: Some(rpc::get_file_response::Payload::Data(
                Bytes::copy_from_slice(chunk),
            )),
        }));
    }
    messages
}

async fn fixture(
    messages: Vec<Result<rpc::GetFileResponse, tonic::Status>>,
    put_error: bool,
    stall: bool,
    put_result: rpc::Result,
) -> (
    Volume,
    Arc<Mutex<Vec<rpc::PutFileRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = FileServer {
        messages: requests.clone(),
        response: Arc::new(messages),
        put_error,
        put_result,
        stall,
    };
    let handle = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(rpc::volume_service_server::VolumeServiceServer::new(server))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    let mut volume = Volume::try_from(rpc::Volume {
        id: "id".into(),
        attributes: Some(rpc::VolumeAttributes {
            name: "data".into(),
            driver: "nfs".into(),
            ..Default::default()
        }),
        state: rpc::VolumeState::Ready as i32,
        ..Default::default()
    })
    .unwrap();
    volume.cache_channel = Some(
        crate::object::cache_channel(&FlameClientCache {
            endpoint: Some(format!("grpc://{address}")),
            ..Default::default()
        })
        .unwrap(),
    );
    (volume, requests, handle)
}

#[tokio::test]
async fn transfers_empty_binary_and_multichunk_files_and_never_retries_put() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    for data in [vec![], vec![0, 255, 17], vec![42; CHUNK_SIZE * 2 + 17]] {
        let (mut volume, requests, server) =
            fixture(response(&data), false, false, rpc::Result::default()).await;
        volume.attributes.name = "DaTa".into();
        let source = root.join("source");
        let destination = root.join("destination");
        std::fs::write(&source, &data).unwrap();
        volume.put_file(&source, "file.bin", false).await.unwrap();
        {
            let requests = requests.lock().unwrap();
            let Some(rpc::put_file_request::Payload::Header(header)) = &requests[0].payload else {
                panic!("missing header")
            };
            assert_eq!(header.volume_name, "data");
            assert_eq!(header.size, data.len() as u64);
            assert_eq!(header.sha256, Sha256::digest(&data).to_vec());
            assert!(!requests[0].overwrite);
            let uploaded: Vec<u8> = requests[1..]
                .iter()
                .flat_map(|message| {
                    assert!(!message.overwrite);
                    let Some(rpc::put_file_request::Payload::Data(data)) = &message.payload else {
                        panic!("expected data")
                    };
                    assert!(data.len() <= CHUNK_SIZE);
                    data.iter().copied()
                })
                .collect();
            assert_eq!(uploaded, data);
        }
        volume
            .get_file("file.bin", &destination, false)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), data);
        std::fs::remove_file(&destination).unwrap();
        server.abort();
    }
    let (volume, requests, server) = fixture(vec![], true, false, rpc::Result::default()).await;
    let source = root.join("source");
    std::fs::write(&source, b"ambiguous").unwrap();
    assert!(volume.put_file(&source, "file.bin", true).await.is_err());
    assert_eq!(
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|message| matches!(
                message.payload,
                Some(rpc::put_file_request::Payload::Header(_))
            ))
            .count(),
        1
    );
    server.abort();
}

#[tokio::test]
async fn malformed_truncated_or_failed_downloads_preserve_destination() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let destination = root.join("output");
    let good = response(b"content");
    let mut cases = vec![vec![], good[1..].to_vec(), good[..1].to_vec()];
    let mut duplicate = good.clone();
    duplicate.push(good[0].clone());
    cases.push(duplicate);
    let mut failed = good.clone();
    failed.push(Err(tonic::Status::unavailable("stream failed")));
    cases.push(failed);
    for mutation in ["digest", "name", "path", "length", "excess"] {
        let mut messages = good.clone();
        let Some(rpc::get_file_response::Payload::Header(header)) =
            messages[0].as_mut().unwrap().payload.as_mut()
        else {
            unreachable!()
        };
        match mutation {
            "digest" => header.sha256[0] ^= 1,
            "name" => header.volume_name = "other".into(),
            "path" => header.path = "elsewhere".into(),
            "length" => header.sha256.truncate(31),
            "excess" => header.size = 1,
            _ => unreachable!(),
        }
        cases.push(messages);
    }
    cases.push(vec![
        good[0].clone(),
        Ok(rpc::GetFileResponse {
            payload: Some(rpc::get_file_response::Payload::Data(Bytes::from(
                vec![0; CHUNK_SIZE + 1],
            ))),
        }),
    ]);
    for messages in cases {
        std::fs::write(&destination, b"existing").unwrap();
        let (volume, _, server) = fixture(messages, false, false, rpc::Result::default()).await;
        assert!(volume
            .get_file("file.bin", &destination, true)
            .await
            .is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        server.abort();
    }
}

#[derive(Clone, Default)]
struct ControlServer(Arc<Mutex<ControlRequests>>);

#[derive(Default)]
struct ControlRequests {
    created: Vec<rpc::VolumeAttributes>,
    fetched: Vec<String>,
    listed: Vec<rpc::ListVolumesRequest>,
    deleted: Vec<String>,
}

fn metadata(name: String, state: rpc::VolumeState) -> rpc::Volume {
    rpc::Volume {
        id: "backend-identity".into(),
        attributes: Some(rpc::VolumeAttributes {
            name,
            driver: "nfs".into(),
            ..Default::default()
        }),
        state: state as i32,
        ..Default::default()
    }
}

struct CreateVolume(ControlServer);
impl tonic::server::UnaryService<rpc::CreateVolumeRequest> for CreateVolume {
    type Response = rpc::Volume;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;
    fn call(&mut self, request: tonic::Request<rpc::CreateVolumeRequest>) -> Self::Future {
        let attributes = request.into_inner().attributes.unwrap();
        let response = metadata(attributes.name.clone(), rpc::VolumeState::Provisioning);
        self.0 .0.lock().unwrap().created.push(attributes);
        std::future::ready(Ok(tonic::Response::new(response)))
    }
}
struct GetVolume(ControlServer);
impl tonic::server::UnaryService<rpc::GetVolumeRequest> for GetVolume {
    type Response = rpc::Volume;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;
    fn call(&mut self, request: tonic::Request<rpc::GetVolumeRequest>) -> Self::Future {
        let name = request.into_inner().name;
        self.0 .0.lock().unwrap().fetched.push(name.clone());
        if name == "missing" {
            return std::future::ready(Err(tonic::Status::not_found("volume absent")));
        }
        std::future::ready(Ok(tonic::Response::new(metadata(
            name,
            rpc::VolumeState::Ready,
        ))))
    }
}
struct ListVolumes(ControlServer);
impl tonic::server::UnaryService<rpc::ListVolumesRequest> for ListVolumes {
    type Response = rpc::VolumeList;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;
    fn call(&mut self, request: tonic::Request<rpc::ListVolumesRequest>) -> Self::Future {
        self.0 .0.lock().unwrap().listed.push(request.into_inner());
        std::future::ready(Ok(tonic::Response::new(rpc::VolumeList {
            volumes: vec![metadata("data".into(), rpc::VolumeState::Ready)],
            paging: Some(rpc::Paging {
                limit: 5,
                number: 2,
                total: Some(7),
            }),
        })))
    }
}
struct DeleteVolume(ControlServer);
impl tonic::server::UnaryService<rpc::DeleteVolumeRequest> for DeleteVolume {
    type Response = rpc::Result;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;
    fn call(&mut self, request: tonic::Request<rpc::DeleteVolumeRequest>) -> Self::Future {
        self.0
             .0
            .lock()
            .unwrap()
            .deleted
            .push(request.into_inner().name);
        std::future::ready(Ok(tonic::Response::new(rpc::Result::default())))
    }
}

impl tonic::server::NamedService for ControlServer {
    const NAME: &'static str = "flame.v1.Frontend";
}
impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>> for ControlServer {
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;
    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        let this = self.clone();
        match request.uri().path() {
            "/flame.v1.Frontend/CreateVolume" => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc.unary(CreateVolume(this), request).await)
            }),
            "/flame.v1.Frontend/GetVolume" => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc.unary(GetVolume(this), request).await)
            }),
            "/flame.v1.Frontend/ListVolumes" => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc.unary(ListVolumes(this), request).await)
            }),
            "/flame.v1.Frontend/DeleteVolume" => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc.unary(DeleteVolume(this), request).await)
            }),
            _ => panic!("unexpected RPC"),
        }
    }
}

#[tokio::test]
async fn crud_preserves_admission_states_canonical_names_filters_and_paging() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = ControlServer::default();
    let requests = service.0.clone();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let incoming_count = accepted.clone();
    let server = tokio::spawn(async move {
        use futures::StreamExt;
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener).inspect(|stream| {
            if stream.is_ok() {
                incoming_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        tonic::transport::Server::builder()
            .add_service(service)
            .add_service(rpc::volume_service_server::VolumeServiceServer::new(
                FileServer {
                    messages: Arc::new(Mutex::new(Vec::new())),
                    response: Arc::new(response(b"shared cache transport")),
                    put_error: false,
                    put_result: rpc::Result::default(),
                    stall: false,
                },
            ))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    let context = crate::apis::FlameContext {
        current_context: "selected".into(),
        contexts: vec![crate::apis::FlameContextEntry {
            name: "selected".into(),
            cluster: crate::apis::FlameClusterConfig {
                endpoint: format!("http://{address}"),
                tls: None,
            },
            cache: Some(FlameClientCache {
                endpoint: Some(format!("grpc://{address}")),
                ..Default::default()
            }),
            package: None,
            app: None,
        }],
    };
    let connection = crate::connect_with_context(context.clone()).await.unwrap();
    let attributes = VolumeAttributes {
        name: "Data".into(),
        driver: "nfs".into(),
        read_only: true,
        capacity_bytes: Some(4096),
        parameters: HashMap::from([("server".into(), "nfs.example".into())]),
    };
    let created = connection.create_volume(&attributes).await.unwrap();
    assert_eq!(created.state, VolumeState::Provisioning);
    assert_eq!(created.name(), "data");
    assert_eq!(created.id, "backend-identity");
    let fetched = connection.get_volume("DATA").await.unwrap();
    assert_eq!(fetched.state, VolumeState::Ready);
    assert!(matches!(
        connection.get_volume("missing").await,
        Err(FlameError::NotFound(_))
    ));
    let filter = VolumeFilter {
        names: vec!["DATA".into()],
        paging: Some(Paging {
            limit: 5,
            number: 2,
            ..Default::default()
        }),
    };
    let listed = connection.list_volumes(Some(&filter)).await.unwrap();
    assert_eq!(listed[0].name(), "data");
    assert_eq!(listed.paging.total, Some(7));
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let source = root.join("source");
    std::fs::write(&source, b"shared cache transport").unwrap();
    for (index, volume) in [&created, &fetched, &listed[0]].into_iter().enumerate() {
        volume.put_file(&source, "file.bin", false).await.unwrap();
        let destination = root.join(format!("output-{index}"));
        volume
            .get_file("file.bin", &destination, false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(destination).unwrap(),
            b"shared cache transport"
        );
    }
    // One frontend connection and one cache connection serve all handles and transfers.
    assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);

    connection.delete_volume("DATA").await.unwrap();
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.created[0].name, "data");
        assert!(requests.created[0].read_only);
        assert_eq!(requests.created[0].capacity_bytes, Some(4096));
        assert_eq!(requests.created[0].parameters["server"], "nfs.example");
        assert_eq!(requests.fetched, vec!["data", "missing"]);
        assert_eq!(requests.listed[0].names, vec!["data"]);
        assert_eq!(requests.listed[0].paging.unwrap().number, 2);
        assert_eq!(requests.deleted, vec!["data"]);
    }

    for cache in [None, Some(FlameClientCache::default())] {
        let mut context = context.clone();
        context.contexts[0].cache = cache;
        let selected = crate::connect_with_context(context).await.unwrap();
        let handle = selected.get_volume("data").await.unwrap();
        assert!(matches!(
            handle.put_file(&source, "file.bin", false).await,
            Err(FlameError::InvalidConfig(_))
        ));
    }
    let frontend_only = crate::client::connect(&format!("http://{address}"))
        .await
        .unwrap();
    assert!(frontend_only
        .get_volume("data")
        .await
        .unwrap()
        .cache_channel()
        .is_err());

    let mut invalid_context = context;
    invalid_context.contexts[0].cache = Some(FlameClientCache {
        endpoint: Some("grpcs://localhost:9090".into()),
        tls: Some(crate::apis::FlameClientTls {
            ca_file: Some(
                root.join("missing-cache-ca.pem")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(matches!(
        crate::connect_with_context(invalid_context).await,
        Err(FlameError::InvalidConfig(_))
    ));

    server.abort();
}

#[tokio::test]
async fn cancelled_download_closes_and_removes_temporary_output() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let destination = root.join("output");
    std::fs::write(&destination, b"existing").unwrap();
    let (volume, _, server) = fixture(
        response(b"not yet sent")[..1].to_vec(),
        false,
        true,
        rpc::Result::default(),
    )
    .await;
    assert!(tokio::time::timeout(
        std::time::Duration::from_millis(100),
        volume.get_file("file.bin", &destination, true)
    )
    .await
    .is_err());
    assert_eq!(std::fs::read(&destination).unwrap(), b"existing");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    server.abort();
}

#[derive(Clone, Default)]
struct InteroperabilityServer(Arc<Mutex<HashMap<String, Vec<u8>>>>);

#[tonic::async_trait]
impl rpc::volume_service_server::VolumeService for InteroperabilityServer {
    async fn put_file(
        &self,
        request: tonic::Request<tonic::Streaming<rpc::PutFileRequest>>,
    ) -> Result<tonic::Response<rpc::Result>, tonic::Status> {
        let route = request
            .metadata()
            .get("x-flame-volume")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let mut input = request.into_inner();
        let first = input.message().await?.unwrap();
        let Some(rpc::put_file_request::Payload::Header(header)) = first.payload else {
            return Err(tonic::Status::invalid_argument("header required"));
        };
        assert_eq!(route, "data");
        assert_eq!(route, header.volume_name);
        assert_eq!(header.volume_name, "data");
        let mut data = Vec::new();
        while let Some(message) = input.message().await? {
            assert!(!message.overwrite);
            let Some(rpc::put_file_request::Payload::Data(chunk)) = message.payload else {
                return Err(tonic::Status::invalid_argument("data required"));
            };
            assert!(chunk.len() <= CHUNK_SIZE);
            data.extend_from_slice(&chunk);
        }
        assert_eq!(data.len() as u64, header.size);
        assert_eq!(Sha256::digest(&data).to_vec(), header.sha256);
        self.0.lock().unwrap().insert(header.path, data);
        Ok(tonic::Response::new(rpc::Result::default()))
    }

    type GetFileStream = <FileServer as rpc::volume_service_server::VolumeService>::GetFileStream;
    async fn get_file(
        &self,
        request: tonic::Request<rpc::GetFileRequest>,
    ) -> Result<tonic::Response<Self::GetFileStream>, tonic::Status> {
        let route = request
            .metadata()
            .get("x-flame-volume")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let request = request.into_inner();
        assert_eq!(route, "data");
        assert_eq!(route, request.volume_name);
        assert_eq!(request.volume_name, "data");
        let data = self
            .0
            .lock()
            .unwrap()
            .get(&request.path)
            .cloned()
            .ok_or_else(|| tonic::Status::not_found("file"))?;
        Ok(tonic::Response::new(Box::pin(stream::iter(response(
            &data,
        )))))
    }
}

/// Explicit cross-language acceptance; ordinary Rust unit tests need no Python.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python SDK; set FLAME_TEST_PYTHON to its interpreter and run explicitly"]
async fn python_and_rust_file_transfers_interoperate() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let endpoint = format!("grpc://{address}");
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(rpc::volume_service_server::VolumeServiceServer::new(
                InteroperabilityServer::default(),
            ))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    let mut volume = Volume::try_from(metadata("data".into(), rpc::VolumeState::Ready)).unwrap();
    volume.cache_channel = Some(
        crate::object::cache_channel(&FlameClientCache {
            endpoint: Some(endpoint.clone()),
            ..Default::default()
        })
        .unwrap(),
    );
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let python = std::env::var_os("FLAME_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let python_source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../python/src");
    let script = r#"
import sys
from types import SimpleNamespace
from flamepy.core import cache
from flamepy.core.types import FlameClientCache
from flamepy.core.volume import Volume
cache._context_cache = SimpleNamespace(cache=FlameClientCache(endpoint=sys.argv[1]))
volume = Volume('DATA')
if sys.argv[2] == 'put':
    volume.put_file(sys.argv[3], 'file.bin', True)
else:
    volume.get_file('file.bin', sys.argv[3], True)
"#;
    for data in [
        vec![],
        (0..=255)
            .cycle()
            .take(CHUNK_SIZE * 2 + 123)
            .collect::<Vec<u8>>(),
    ] {
        let source = root.join("source");
        std::fs::write(&source, &data).unwrap();
        let output = tokio::process::Command::new(&python)
            .arg("-c")
            .arg(script)
            .args([endpoint.as_str(), "put"])
            .arg(&source)
            .env("PYTHONPATH", &python_source)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "Python upload: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rust_output = root.join("rust-output");
        volume
            .get_file("file.bin", &rust_output, true)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&rust_output).unwrap(), data);
        volume.put_file(&source, "file.bin", true).await.unwrap();
        let python_output = root.join("python-output");
        let output = tokio::process::Command::new(&python)
            .arg("-c")
            .arg(script)
            .args([endpoint.as_str(), "get"])
            .arg(&python_output)
            .env("PYTHONPATH", &python_source)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "Python download: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(&python_output).unwrap(), data);
    }
    server.abort();
}

#[tokio::test]
async fn handles_without_selected_cache_cannot_fall_back_to_another_context() {
    let volume = Volume::try_from(metadata("data".into(), rpc::VolumeState::Ready)).unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let source = root.join("source");
    std::fs::write(&source, b"stay in this cluster").unwrap();
    assert!(
        matches!(volume.put_file(&source, "file.bin", false).await, Err(FlameError::InvalidConfig(message)) if message.contains("cache configuration not found"))
    );
    let destination = root.join("destination");
    std::fs::write(&destination, b"existing").unwrap();
    assert!(
        matches!(volume.get_file("file.bin", &destination, true).await, Err(FlameError::InvalidConfig(message)) if message.contains("cache configuration not found"))
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"existing");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
}

#[tokio::test]
async fn nonzero_put_result_is_reported_after_full_upload_without_retry() {
    let temporary = tempfile::tempdir().unwrap();
    let source = temporary.path().canonicalize().unwrap().join("source");
    let content = vec![37u8; CHUNK_SIZE + 19];
    std::fs::write(&source, &content).unwrap();
    for return_code in [-1, 1] {
        let (volume, requests, server) = fixture(
            vec![],
            false,
            false,
            rpc::Result {
                return_code,
                message: Some("upload rejected after streaming".into()),
            },
        )
        .await;
        let error = volume
            .put_file(&source, "file.bin", false)
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("upload rejected after streaming"));
        {
            let requests = requests.lock().unwrap();
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| matches!(
                        request.payload,
                        Some(rpc::put_file_request::Payload::Header(_))
                    ))
                    .count(),
                1
            );
            let received: usize = requests
                .iter()
                .map(|request| match &request.payload {
                    Some(rpc::put_file_request::Payload::Data(data)) => data.len(),
                    _ => 0,
                })
                .sum();
            assert_eq!(received, content.len());
        }
        server.abort();
    }
}
