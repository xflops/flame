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

//! gRPC request and response adapters for named-volume files.

use std::sync::Arc;

use rpc::flame::v1::volume_service_server::VolumeService;
use rpc::flame::v1::{GetFileRequest, PutFileRequest, Result as FlameResult};
use tonic::{Request, Response, Status, Streaming};

use super::{ResponseStream, VolumeCache};

pub struct GrpcVolumeServer {
    manager: Arc<VolumeCache>,
}

impl GrpcVolumeServer {
    pub fn new(manager: Arc<VolumeCache>) -> Self {
        Self { manager }
    }
}

#[tonic::async_trait]
impl VolumeService for GrpcVolumeServer {
    async fn put_file(
        &self,
        request: Request<Streaming<PutFileRequest>>,
    ) -> Result<Response<FlameResult>, Status> {
        self.manager.upload(request.into_inner()).await?;
        Ok(Response::new(FlameResult::default()))
    }

    type GetFileStream = ResponseStream;

    async fn get_file(
        &self,
        request: Request<GetFileRequest>,
    ) -> Result<Response<Self::GetFileStream>, Status> {
        Ok(Response::new(
            self.manager.download(request.into_inner()).await?,
        ))
    }
}

#[cfg(test)]
#[path = "tests/grpc.rs"]
mod tests;
