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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use flame_rs::agent::{CommandResult, Sandbox, SandboxSession};
use flame_rs::{Connection, TaskHandle, VolumeMount};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{Mutex, OnceCell};

#[derive(Parser)]
#[command(version, about = "Run Flame sandbox tools over MCP stdio")]
struct Args {
    /// OCI image for newly created sandboxes.
    #[arg(long, default_value = "python:3.12-slim")]
    image: String,
    /// Existing Flame volume to mount at /workspace.
    #[arg(long)]
    volume: Option<String>,
    /// Existing local directory for file transfers. Disabled by default.
    #[arg(long, requires = "volume")]
    exchange: Option<PathBuf>,
}

#[derive(Deserialize, JsonSchema)]
struct Command {
    /// Shell script or Python source to run inside the sandbox.
    code: String,
    /// Either shell (default) or python.
    language: Option<String>,
    /// Execution limit in seconds, default 60.
    timeout: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct OpenSandbox {
    /// ID of an existing, open flmbox session.
    session_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct Task {
    task_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct Transfer {
    /// Single file name in the configured local exchange directory.
    local: String,
    /// Relative path inside the mounted volume.
    remote: String,
}

struct Active {
    attached: bool,
    sandbox: SandboxSession,
    tasks: HashMap<String, TaskHandle<CommandResult>>,
}

#[derive(Clone)]
struct Server {
    args: Arc<Args>,
    active: Arc<Mutex<Option<Active>>>,
    connection: Arc<OnceCell<Connection>>,
}

type Reply = Result<String, String>;

fn output(bytes: &[u8]) -> String {
    const LIMIT: usize = 16 * 1024;
    if bytes.len() > LIMIT {
        format!("{}\n[truncated]", String::from_utf8_lossy(&bytes[..LIMIT]))
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn local_path(dir: &Path, file: &str) -> Result<PathBuf, String> {
    if file.contains(['\\', '\0']) || Path::new(file).file_name() != Some(file.as_ref()) {
        return Err("local must be a single file name".into());
    }
    Ok(dir.join(file))
}

fn pending(id: &str) -> String {
    json!({"task_id":id, "status":"pending"}).to_string()
}

impl Active {
    async fn start(&mut self, command: Command) -> Reply {
        if self.tasks.len() >= 64 {
            return Err("collect outstanding results before submitting more tasks".into());
        }
        let future = self
            .sandbox
            .submit(
                &command.code,
                command.language.as_deref().unwrap_or("shell"),
                Duration::from_secs(command.timeout.unwrap_or(60).into()),
            )
            .await
            .map_err(|e| e.to_string())?;
        let id = format!("{}/{}", self.sandbox.id(), future.id());
        self.tasks.insert(id.clone(), future.into());
        Ok(id)
    }

    async fn collect(&mut self, id: &str) -> Reply {
        let task = self
            .tasks
            .get_mut(id)
            .ok_or("unknown or already collected task")?;
        let Ok(result) = tokio::time::timeout(Duration::from_secs(5), task).await else {
            return Ok(pending(id));
        };
        self.tasks.remove(id);
        let result = result
            .map_err(|e| e.to_string())?
            .ok_or("missing command result")?;
        Ok(json!({
            "task_id": id,
            "status": "completed",
            "exit_code": result.exit_code,
            "stdout": output(&result.stdout),
            "stderr": output(&result.stderr),
        })
        .to_string())
    }
}

impl Server {
    fn new(args: Args) -> Self {
        Self {
            args: Arc::new(args),
            active: Default::default(),
            connection: Default::default(),
        }
    }

    // Discovery and local validation work offline. All tools share the same Flame context.
    async fn connection(&self) -> Result<&Connection, String> {
        self.connection
            .get_or_try_init(flame_rs::connect)
            .await
            .map_err(|e| e.to_string())
    }

    async fn transfer(&self, file: Transfer, upload: bool) -> Reply {
        let dir = self
            .args
            .exchange
            .as_deref()
            .ok_or("file transfers require --exchange and --volume")?;
        let local = local_path(dir, &file.local)?;
        let name = self.args.volume.as_deref().ok_or("missing --volume")?;
        let connection = self.connection().await?;
        let volume = connection
            .get_volume(name)
            .await
            .map_err(|e| e.to_string())?;
        if upload {
            volume.put_file(local, &file.remote, false).await
        } else {
            volume.get_file(&file.remote, local, false).await
        }
        .map_err(|e| e.to_string())?;
        Ok("File transferred".into())
    }

    async fn activate(&self, session_id: Option<&str>) -> Reply {
        let mut active = self.active.lock().await;
        let session = if let Some(current) = active.as_ref() {
            if session_id.is_some_and(|id| id != current.sandbox.id())
                || (session_id.is_none() && current.attached)
            {
                return Err("another sandbox is active".into());
            }
            current
        } else {
            let builder = if let Some(id) = session_id {
                Sandbox::new().with_id(id)
            } else {
                let mut builder = Sandbox::new().with_image(&self.args.image);
                if let Some(name) = &self.args.volume {
                    let mount = VolumeMount {
                        mount_path: "/workspace".into(),
                        ..Default::default()
                    };
                    builder = builder.with_volumes(HashMap::from([(name.clone(), mount)]));
                }
                builder
            };
            let sandbox = builder
                .connect_with(self.connection().await?)
                .await
                .map_err(|e| e.to_string())?;
            active.insert(Active {
                attached: session_id.is_some(),
                sandbox,
                tasks: HashMap::new(),
            })
        };
        let mounts: Vec<_> = session.sandbox.volumes().iter().map(|(name, mount)| {
            json!({"name": name, "path": mount.mount_path, "read_only": mount.read_only})
        }).collect();
        Ok(json!({
            "session_id": session.sandbox.id(),
            "attached": session.attached,
            "mounts": mounts,
        })
        .to_string())
    }

    async fn shutdown(&self) -> Result<(), String> {
        let mut active = self.active.lock().await;
        if let Some(session) = active.take() {
            if !session.attached {
                session.sandbox.close().await.map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

#[tool_router]
impl Server {
    /// Create a non-recoverable sandbox or reuse the one created by this server.
    #[tool]
    async fn create_sandbox(&self) -> Reply {
        self.activate(None).await
    }

    /// Attach to an existing open flmbox session by ID. Its original image and mounts apply.
    #[tool]
    async fn open_sandbox(&self, Parameters(request): Parameters<OpenSandbox>) -> Reply {
        if request.session_id.trim().is_empty() {
            return Err("session_id is required".into());
        }
        self.activate(Some(&request.session_id)).await
    }

    /// Run one command. If still pending after five seconds, use get_result with its task_id.
    #[tool]
    async fn execute(&self, Parameters(command): Parameters<Command>) -> Reply {
        let mut active = self.active.lock().await;
        let session = active
            .as_mut()
            .ok_or("call create_sandbox or open_sandbox first")?;
        let id = session.start(command).await?;
        session.collect(&id).await
    }

    /// Submit an independent command for parallel execution and return its task_id immediately.
    #[tool]
    async fn submit(&self, Parameters(command): Parameters<Command>) -> Reply {
        let mut active = self.active.lock().await;
        let session = active
            .as_mut()
            .ok_or("call create_sandbox or open_sandbox first")?;
        Ok(pending(&session.start(command).await?))
    }

    /// Wait up to five seconds for a result. Poll pending tasks again. Completed results are consumed.
    #[tool]
    async fn get_result(&self, Parameters(task): Parameters<Task>) -> Reply {
        let mut active = self.active.lock().await;
        active
            .as_mut()
            .ok_or("call create_sandbox or open_sandbox first")?
            .collect(&task.task_id)
            .await
    }

    /// Copy a file from the local exchange directory to the configured volume without overwriting.
    #[tool]
    async fn upload_file(&self, Parameters(file): Parameters<Transfer>) -> Reply {
        self.transfer(file, true).await
    }

    /// Copy a volume file to the local exchange directory without overwriting.
    #[tool]
    async fn download_file(&self, Parameters(file): Parameters<Transfer>) -> Reply {
        self.transfer(file, false).await
    }

    /// Close the active sandbox for all clients, including a reopened session. Discard outstanding results.
    #[tool]
    async fn close_sandbox(&self) -> Reply {
        let mut active = self.active.lock().await;
        if let Some(session) = active.as_ref() {
            session.sandbox.close().await.map_err(|e| e.to_string())?;
            *active = None;
        }
        Ok("Sandbox closed".into())
    }
}

#[tool_handler]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("flmmcp", env!("CARGO_PKG_VERSION")))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Args::parse();
    if let Some(dir) = &args.exchange {
        if !dir.is_dir() {
            return Err("--exchange must be an existing directory".into());
        }
        args.exchange = Some(dir.canonicalize()?);
    }
    let server = Server::new(args);
    let result = server
        .clone()
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await;
    server.shutdown().await?;
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_allows_only_a_single_file_name() {
        let root = Path::new("/exchange");
        for path in [
            "", ".", "..", "../x", "x/y", "/x", "./x", "x/", "a\\b", "a\0b",
        ] {
            assert!(local_path(root, path).is_err(), "{path:?}");
        }
        assert_eq!(local_path(root, "data.csv").unwrap(), root.join("data.csv"));
        assert!(Args::try_parse_from(["flmmcp", "--exchange", "."]).is_err());
    }

    #[test]
    fn command_output_is_bounded_and_handles_binary_data() {
        assert_eq!(output(b"hi\xff"), "hi\u{fffd}");
        assert!(output(&[b'x'; 20_000]).ends_with("\n[truncated]"));
    }
}
