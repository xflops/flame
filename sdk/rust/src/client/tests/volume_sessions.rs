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
use std::sync::Mutex;
use tonic::codegen::{http, BoxFuture, Service};

type SessionRequests = Arc<Mutex<Vec<(&'static str, String, Option<rpc::SessionSpec>)>>>;

#[derive(Clone, Default)]
struct FrontendStub {
    requests: SessionRequests,
}

impl tonic::server::NamedService for FrontendStub {
    const NAME: &'static str = "flame.v1.Frontend";
}

fn session_response(
    requests: &SessionRequests,
    method: &'static str,
    id: String,
    spec: Option<rpc::SessionSpec>,
) -> std::future::Ready<Result<tonic::Response<rpc::Session>, tonic::Status>> {
    requests
        .lock()
        .unwrap()
        .push((method, id.clone(), spec.clone()));
    std::future::ready(Ok(tonic::Response::new(rpc::Session {
        metadata: Some(rpc::Metadata {
            id,
            ..Default::default()
        }),
        spec: Some(spec.unwrap_or_else(|| rpc::SessionSpec {
            application: "restored-app".into(),
            ..Default::default()
        })),
        status: Some(rpc::SessionStatus::default()),
    })))
}

struct CreateSession(SessionRequests);

impl tonic::server::UnaryService<rpc::CreateSessionRequest> for CreateSession {
    type Response = rpc::Session;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;

    fn call(&mut self, request: tonic::Request<rpc::CreateSessionRequest>) -> Self::Future {
        let request = request.into_inner();
        session_response(&self.0, "create", request.session_id, request.session)
    }
}

struct OpenSession(SessionRequests);

impl tonic::server::UnaryService<rpc::OpenSessionRequest> for OpenSession {
    type Response = rpc::Session;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;

    fn call(&mut self, request: tonic::Request<rpc::OpenSessionRequest>) -> Self::Future {
        let request = request.into_inner();
        session_response(&self.0, "open", request.session_id, request.session)
    }
}

impl Service<http::Request<tonic::body::Body>> for FrontendStub {
    type Response = http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let requests = self.requests.clone();
        match request.uri().path() {
            "/flame.v1.Frontend/CreateSession" => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc.unary(CreateSession(requests), request).await)
            }),
            "/flame.v1.Frontend/OpenSession" => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc.unary(OpenSession(requests), request).await)
            }),
            path => panic!("unexpected RPC: {path}"),
        }
    }
}

#[tokio::test]
async fn create_and_open_forward_canonical_volume_mounts() {
    let stub = FrontendStub::default();
    let requests = stub.requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(stub)
            .serve_with_incoming_shutdown(
                tonic::codegen::tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = stopped.await;
                },
            )
            .await
            .unwrap();
    });
    let connection = connect(&endpoint).await.unwrap();
    let attrs =
        SessionAttributes::from(SessionOptions::new("MixedCaseApp").id("Session-A").volumes(
            HashMap::from([(
                "WorkSPACE".into(),
                VolumeMount {
                    source: None,
                    mount_path: "/Mixed/Workspace".into(),
                    read_only: true,
                },
            )]),
        ));
    for session in [
        connection.create_session(&attrs).await.unwrap(),
        connection
            .open_session(&attrs.id, Some(&attrs))
            .await
            .unwrap(),
    ] {
        assert_eq!(session.id, "Session-A");
        assert_eq!(session.application, "MixedCaseApp");
        assert_eq!(session.volumes["workspace"].mount_path, "/Mixed/Workspace");
        assert!(session.volumes["workspace"].read_only);
    }
    connection.open_session(&attrs.id, None).await.unwrap();
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for (request, method) in requests[..2].iter().zip(["create", "open"]) {
            assert_eq!(request.0, method);
            assert_eq!(request.1, "Session-A");
            let spec = request.2.as_ref().unwrap();
            assert_eq!(spec.application, "MixedCaseApp");
            assert_eq!(spec.volumes.len(), 1);
            assert_eq!(spec.volumes["workspace"].mount_path, "/Mixed/Workspace");
            assert!(spec.volumes["workspace"].read_only);
        }
        assert!(requests[2].2.is_none());
    }
    assert!(attrs.volumes.contains_key("WorkSPACE"));
    shutdown.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn mutated_duplicate_aliases_are_rejected_before_rpc() {
    let connection = Connection {
        channel: Endpoint::from_static("http://127.0.0.1:0").connect_lazy(),
        watch_managers: Arc::default(),
        cache_channel: None,
    };
    let mut attrs = SessionOptions::new("app")
        .volumes(HashMap::from([(
            "workspace".into(),
            VolumeMount {
                source: None,
                mount_path: "/Workspace".into(),
                read_only: false,
            },
        )]))
        .into_session_attributes()
        .unwrap();
    attrs.volumes.insert(
        "WORKSPACE".into(),
        VolumeMount {
            source: None,
            mount_path: "/other".into(),
            read_only: false,
        },
    );
    for result in [
        connection.create_session(&attrs).await,
        connection.open_session(&attrs.id, Some(&attrs)).await,
    ] {
        assert!(
            matches!(result, Err(FlameError::InvalidConfig(message)) if message.contains("duplicate volume name"))
        );
    }
}
