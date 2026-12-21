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

//! Run shell or Python commands in a new or existing flmbox session.

use std::collections::HashMap;
use std::time::Duration;

use serde_derive::{Deserialize, Serialize};

use crate::apis::{CommonData, FlameError, TaskInput, TaskOutput};
use crate::{
    Connection, FromTaskOutput, IntoCommonData, IntoTaskInput, Session, SessionOptions, TaskFuture,
    TaskHandle, VolumeMount,
};

/// Configure a flmbox session without opening a connection.
#[derive(Default)]
pub struct Sandbox {
    id: Option<String>,
    image: Option<String>,
    volumes: HashMap<String, VolumeMount>,
}

/// An active flmbox session. Call [`SandboxSession::close`] when all tasks are finished.
pub struct SandboxSession {
    session: Session,
}

/// Process output, including commands that exited with a nonzero status.
#[derive(Debug, Deserialize)]
pub struct CommandResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl FromTaskOutput for CommandResult {
    fn from_task_output(output: Option<TaskOutput>) -> Result<Option<Self>, FlameError> {
        output
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()
            .map_err(|e| FlameError::Internal(format!("invalid flmbox result: {e}")))
    }
}

#[derive(Serialize)]
struct SandboxConfig<'a> {
    image: &'a str,
}

impl IntoCommonData for SandboxConfig<'_> {
    fn into_common_data(self) -> Result<CommonData, FlameError> {
        if self.image.trim().is_empty() {
            return Err(FlameError::InvalidConfig(
                "sandbox image is required".into(),
            ));
        }
        serde_json::to_vec(&self)
            .map(Into::into)
            .map_err(|e| FlameError::Internal(e.to_string()))
    }
}

#[derive(Serialize)]
struct Command<'a> {
    code: &'a str,
    language: &'a str,
    timeout: f64,
}

impl IntoTaskInput for Command<'_> {
    fn into_task_input(self) -> Result<Option<TaskInput>, FlameError> {
        if self.code.is_empty()
            || !matches!(self.language, "shell" | "python")
            || self.timeout <= 0.0
        {
            return Err(FlameError::InvalidConfig(
                "expected nonempty shell or python code and a positive timeout".into(),
            ));
        }
        serde_json::to_vec(&self)
            .map(|bytes| Some(bytes.into()))
            .map_err(|e| FlameError::Internal(e.to_string()))
    }
}

impl Sandbox {
    /// Configure a new sandbox with an image or reopen an existing one by ID.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reopen an existing flmbox session using its original image and mounts.
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    /// Mount named volumes at absolute paths inside the sandbox.
    pub fn with_volumes(mut self, volumes: HashMap<String, VolumeMount>) -> Self {
        self.volumes = volumes;
        self
    }

    fn session_options(self) -> Result<SessionOptions, FlameError> {
        SessionOptions::new("flmbox")
            .recoverable(false)
            .volumes(self.volumes)
            .common_data(SandboxConfig {
                image: self.image.as_deref().unwrap_or_default(),
            })
    }

    /// Connect using the current Flame context.
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), flame_rs::apis::FlameError> {
    /// use flame_rs::agent::Sandbox;
    ///
    /// let sandbox = Sandbox::new().with_image("python:3.12-slim").connect().await?;
    /// let result = sandbox.run("echo hello", "shell", std::time::Duration::from_secs(30)).await;
    /// sandbox.close().await?;
    /// assert_eq!(result?.stdout, b"hello\n");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn connect(self) -> Result<SandboxSession, FlameError> {
        self.start(None).await
    }

    /// Reuse an existing connection for creation or reopening.
    pub async fn connect_with(self, connection: &Connection) -> Result<SandboxSession, FlameError> {
        self.start(Some(connection)).await
    }

    async fn start(self, connection: Option<&Connection>) -> Result<SandboxSession, FlameError> {
        let session = if let Some(id) = self.id {
            if id.trim().is_empty() || self.image.is_some() || !self.volumes.is_empty() {
                return Err(FlameError::InvalidConfig(
                    "reopening requires a nonempty session ID without image or volume overrides"
                        .into(),
                ));
            }
            let session = match connection {
                Some(conn) => conn.open_session(&id, None).await?,
                None => crate::open_session(id).await?,
            };
            if session.application != "flmbox" {
                return Err(FlameError::InvalidConfig(format!(
                    "session {} is not a flmbox sandbox",
                    session.id
                )));
            }
            session
        } else {
            let options = self.session_options()?;
            match connection {
                Some(conn) => conn.create_session_with(options).await?,
                None => crate::create_session(options).await?,
            }
        };
        Ok(SandboxSession { session })
    }
}

impl SandboxSession {
    pub fn id(&self) -> &str {
        &self.session.id
    }

    /// Named mounts from the session, including when reopened by ID.
    pub fn volumes(&self) -> &HashMap<String, VolumeMount> {
        &self.session.volumes
    }

    /// Run one command and wait for its output. Nonzero exit codes are returned
    /// in [`CommandResult`]. Use [`Self::submit`] for parallel commands.
    pub async fn run(
        &self,
        code: &str,
        language: &str,
        timeout: Duration,
    ) -> Result<CommandResult, FlameError> {
        let task = self.submit(code, language, timeout).await?;
        TaskHandle::from(task)
            .await?
            .ok_or_else(|| FlameError::Internal("missing command result".into()))
    }

    /// Submit a shell or Python task. Await the returned future for its result.
    /// Parallel tasks can run on different executors. Share files through volumes.
    pub async fn submit(
        &self,
        code: &str,
        language: &str,
        timeout: Duration,
    ) -> Result<TaskFuture<CommandResult>, FlameError> {
        self.session
            .run(Command {
                code,
                language,
                timeout: timeout.as_secs_f64(),
            })
            .await
    }

    /// Close the session and release its in-memory task data.
    pub async fn close(&self) -> Result<(), FlameError> {
        self.session.close().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn flmbox_wire_format() {
        let volumes = HashMap::from([
            (
                "dataset".into(),
                VolumeMount {
                    mount_path: "/data".into(),
                    read_only: true,
                    ..Default::default()
                },
            ),
            (
                "results".into(),
                VolumeMount {
                    mount_path: "/workspace".into(),
                    ..Default::default()
                },
            ),
        ]);
        let options = Sandbox::new()
            .with_image("python:3.12-slim")
            .with_volumes(volumes.clone())
            .session_options()
            .unwrap()
            .into_session_attributes()
            .unwrap();
        assert_eq!(options.application, "flmbox");
        assert!(!options.recoverable);
        assert_eq!(options.volumes, volumes);
        let config = options.common_data.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&config).unwrap(),
            json!({"image":"python:3.12-slim"})
        );
        let command = Command {
            code: "print(1)",
            language: "python",
            timeout: 2.5,
        };
        let bytes = command.into_task_input().unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"language":"python","code":"print(1)","timeout":2.5})
        );
        let result = CommandResult::from_task_output(Some(
            r#"{"exit_code":7,"stdout":[255,0],"stderr":[10]}"#.into(),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(result.exit_code, 7);
        assert_eq!(result.stdout, [255, 0]);
        assert_eq!(result.stderr, [10]);
    }

    #[tokio::test]
    async fn missing_image_fails_before_connecting() {
        for builder in [Sandbox::new(), Sandbox::new().with_image(" ")] {
            assert!(matches!(
                builder.connect().await,
                Err(FlameError::InvalidConfig(message)) if message == "sandbox image is required"
            ));
        }
    }

    #[tokio::test]
    async fn reopening_rejects_empty_ids_and_creation_options() {
        for builder in [
            Sandbox::new().with_id(" "),
            Sandbox::new().with_id("existing").with_image("new"),
            Sandbox::new()
                .with_id("existing")
                .with_volumes(HashMap::from([("data".into(), VolumeMount::default())])),
        ] {
            assert!(
                matches!(builder.connect().await, Err(FlameError::InvalidConfig(message)) if message.contains("reopening"))
            );
        }
    }

    #[test]
    fn invalid_sandbox_requests() {
        for (code, language, timeout) in [
            ("", "python", 1.),
            ("ls", "shell", 0.),
            ("ls", "unknown", 1.),
        ] {
            assert!(Command {
                code,
                language,
                timeout
            }
            .into_task_input()
            .is_err());
        }
    }
}
