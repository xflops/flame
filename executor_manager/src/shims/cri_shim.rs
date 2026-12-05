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

use std::collections::{BTreeMap, HashMap};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cri_rs::{
    ContainerRuntimeState, ContainerSecurityContext, ContainerSpec, Mount, ResourceLimits,
    WorkloadFilter, WorkloadHandle, WorkloadManager, WorkloadMetadata, WorkloadSpec,
};
use stdng::{async_ptr, await_ptr};
use url::Url;
use uuid::Uuid;

use crate::appmgr::{ApplicationInstallation, ApplicationManager, InstallationMountKind};
use crate::devices::DeviceAssignments;
use crate::executor::Executor;
use crate::shims::grpc_shim::{ready_file, GrpcShim};
use crate::shims::{Shim, ShimPtr};
use crate::volumes::{Publication, VolumeManager};
use common::apis::{ApplicationContext, SessionContext, TaskContext, Volume};
use common::ctx::FlameClusterContext;
use common::{
    FlameError, FLAME_CACHE_ENDPOINT, FLAME_CA_FILE, FLAME_ENDPOINT, FLAME_INSTANCE_ENDPOINT,
    FLAME_LOG,
};

const WORK_ROOT: &str = "/var/lib/flame/executors";
const LOG_ROOT: &str = "/var/log/flame/executors";
const INSTANCE_SOCKET: &str = "instance.sock";
const RUST_LOG: &str = "RUST_LOG";
const DEFAULT_LOG_LEVEL: &str = "info";

fn volume_root() -> PathBuf {
    crate::volumes::root().join("cri")
}

#[cfg(target_os = "linux")]
pub(super) async fn recover(ctx: &FlameClusterContext) -> Result<(), FlameError> {
    let root = volume_root();
    if root.exists() {
        let volumes = VolumeManager::prepare(&root, &ctx.cluster.executors.volumes).await?;
        // Containerd workloads outlive FEM, so their consumers must be stopped
        // through CRI before retiring the journaled Node publications.
        for executor in volumes.pending_executors()? {
            destroy_persisted_instance(&executor).await?;
            volumes.cleanup(&executor).await?;
        }
    }
    Ok(())
}

pub struct CriShim {
    executor: Executor,
    app: Option<ApplicationContext>,
    manager: Option<WorkloadManager>,
    handle: Option<WorkloadHandle>,
    instance_client: Option<GrpcShim>,
    work_dir: Option<PathBuf>,
    volume_manager: Option<VolumeManager>,
    volume_mounts: Vec<Publication>,
}

impl CriShim {
    pub fn new_ptr(executor: &Executor, app: Option<&ApplicationContext>) -> ShimPtr {
        let mut executor = executor.clone();
        if let Some(session) = &executor.session {
            executor.volumes = session.volumes.clone();
        }
        async_ptr(Self {
            executor,
            app: app.cloned(),
            manager: None,
            handle: None,
            instance_client: None,
            work_dir: None,
            volume_manager: None,
            volume_mounts: Vec::new(),
        })
    }

    /// Reconnect a surviving executor service after device assignments have
    /// been restored. Recovery never deletes a workload or replaces its socket.
    async fn recover(&mut self) -> Result<bool, FlameError> {
        let executor = &self.executor;
        validate_path_component(&executor.id)?;
        let filter = WorkloadFilter::new(executor.id.clone())?;
        let mut manager = WorkloadManager::connect().await?;
        let mut handles = manager.list_workload(&filter).await?;
        if handles.is_empty() {
            return Ok(false);
        }
        if !self.executor.volumes.is_empty() {
            return Err(FlameError::InvalidState(
                "cannot adopt a retained CRI service with unverified volume mounts; release required".into(),
            ));
        }
        if handles.len() != 1 {
            return Err(FlameError::InvalidState(format!(
                "executor <{}> has {} surviving CRI workloads; refusing ambiguous recovery",
                executor.id,
                handles.len()
            )));
        }
        let handle = handles.pop().expect("validated single workload");
        let status = manager.status(&handle).await?;
        validate_recovery_status(executor, &status)?;

        let work_dir = Path::new(WORK_ROOT).join(&executor.id);
        let mut instance_client = GrpcShim::new_at(&work_dir.join(INSTANCE_SOCKET))?;
        tokio::time::timeout(Duration::from_secs(30), instance_client.connect())
            .await
            .map_err(|_| {
                FlameError::Network(format!(
                    "timed out reconnecting to CRI executor <{}>",
                    executor.id
                ))
            })??;
        tracing::info!(executor_id = %executor.id, sandbox_id = %handle.sandbox_id(),
            "Recovered retained CRI executor service");
        self.manager = Some(manager);
        self.handle = Some(handle);
        self.instance_client = Some(instance_client);
        self.work_dir = Some(work_dir);
        Ok(true)
    }

    async fn create(&mut self, app_manager: &ApplicationManager) -> Result<(), FlameError> {
        if self.handle.is_some() {
            return Ok(());
        }
        // A retained container is the executor's existing service. Reconnect
        // before installation or any work-directory/socket mutation.
        if self.recover().await? {
            return Ok(());
        }
        if !self.executor.volumes.is_empty() {
            let session = self.executor.session.as_ref().ok_or_else(|| {
                FlameError::InvalidState("CRI volume creation requires a session context".into())
            })?;
            let endpoints = &self
                .executor
                .context
                .as_ref()
                .ok_or_else(|| {
                    FlameError::InvalidState("CRI executor is missing cluster context".into())
                })?
                .cluster
                .executors
                .volumes;
            self.volume_manager = Some(VolumeManager::prepare(&volume_root(), endpoints).await?);
            self.volume_mounts = self
                .volume_manager
                .as_ref()
                .expect("prepared volume manager")
                .publish(
                    &self.executor.id,
                    &session.resolved_volumes,
                    &self.executor.volumes,
                )
                .await?;
        }
        let create_started = Instant::now();
        let executor = &self.executor;
        let app = self.app.as_ref().ok_or_else(|| {
            FlameError::InvalidState("cleanup-only CRI shim cannot create an instance".to_string())
        })?;
        validate_inputs(executor, app)?;
        let context = executor.context.as_ref().ok_or_else(|| {
            FlameError::InvalidState("CRI executor is missing cluster context".to_string())
        })?;
        let install_started = Instant::now();
        let installation = app_manager.install(app).await?;
        tracing::debug!(
            executor_id = %executor.id,
            phase = "install_application",
            elapsed_ms = install_started.elapsed().as_secs_f64() * 1000.0,
            "CRI shim startup phase completed"
        );

        let (work_dir, uid, gid) = prepare_executor_directory(&executor.id)?;
        let mut directory_guard = DirectoryGuard::new(work_dir.clone());
        let log_dir = Path::new(LOG_ROOT).join(&executor.id);
        fs::create_dir_all(&log_dir).map_err(|error| {
            FlameError::Storage(format!(
                "failed to create CRI log directory <{}>: {error}",
                log_dir.display()
            ))
        })?;
        let socket = work_dir.join(INSTANCE_SOCKET);
        remove_stale_socket(&socket)?;
        remove_stale_socket(&ready_file(&socket))?;

        let log_level = std::env::var(RUST_LOG).unwrap_or_else(|_| DEFAULT_LOG_LEVEL.to_string());
        let mut env = build_environment(
            &app.environments,
            &context.cluster.endpoint,
            context.cache.as_ref().map(|cache| cache.endpoint.as_str()),
            &socket,
            &log_level,
        );
        let mut installation_mounts = container_mounts(&work_dir, &installation)?;
        let installed_environment = rebase_install_environment(&installation, &installation_mounts);
        merge_install_environment(&mut env, &installed_environment);
        append_volume_mounts(&mut installation_mounts, &self.volume_mounts)?;
        let cdi = apply_assignments(&executor.assignments, &mut env)?;
        let ca_sources = endpoint_ca_files(context);
        if !ca_sources.is_empty() {
            let ca_target = work_dir.join("ca.crt");
            stage_ca_bundle(&ca_sources, &ca_target)?;
            #[cfg(unix)]
            fs::set_permissions(&ca_target, fs::Permissions::from_mode(0o400))?;
            env.insert(
                FLAME_CA_FILE.to_string(),
                ca_target.to_string_lossy().to_string(),
            );
        }

        let image = app.image.clone().ok_or_else(|| {
            FlameError::InvalidConfig(format!("CRI application <{}> requires an image", app.name))
        })?;
        let command = app
            .command
            .as_deref()
            .map(|command| expand_container_environment(command, &env))
            .transpose()?;
        let args = app
            .arguments
            .iter()
            .map(|argument| expand_container_environment(argument, &env))
            .collect::<Result<Vec<_>, _>>()?;
        let workload_uid = Uuid::new_v4().to_string();
        let spec = WorkloadSpec {
            metadata: WorkloadMetadata {
                name: workload_name(&app.name, &executor.id),
                namespace: "flame".to_string(),
                uid: workload_uid,
                executor_id: executor.id.clone(),
                application: app.name.clone(),
            },
            containers: vec![ContainerSpec {
                name: "application".to_string(),
                image,
                command,
                args,
                env,
                working_directory: app.working_directory.clone().unwrap_or_default(),
                mounts: installation_mounts,
                resources: ResourceLimits {
                    cpu: executor.resreq.cpu,
                    memory: executor.resreq.memory,
                },
                security_context: ContainerSecurityContext {
                    run_as_user: Some(uid),
                    run_as_group: Some(gid),
                    supplemental_groups: vec![gid],
                },
                cdi,
            }],
            log_directory: log_dir.to_string_lossy().to_string(),
        };

        let manager_connect_started = Instant::now();
        let mut manager = WorkloadManager::connect().await?;
        tracing::debug!(
            executor_id = %executor.id,
            phase = "manager_connect",
            elapsed_ms = manager_connect_started.elapsed().as_secs_f64() * 1000.0,
            "CRI shim startup phase completed"
        );
        let workload_create_started = Instant::now();
        let handle = match manager.create(&spec).await {
            Ok(handle) => handle,
            Err(error) => return Err(error),
        };
        tracing::debug!(
            executor_id = %executor.id,
            phase = "workload_create",
            elapsed_ms = workload_create_started.elapsed().as_secs_f64() * 1000.0,
            "CRI shim startup phase completed"
        );
        let mut instance_client = match GrpcShim::new_at(&socket) {
            Ok(client) => client,
            Err(primary) => {
                let cleanup = manager.delete(&handle).await.err();
                return Err(with_cleanup(primary, cleanup));
            }
        };

        let readiness_started = Instant::now();
        let readiness = tokio::time::timeout(Duration::from_secs(30), async {
            let monitor = async {
                loop {
                    let status = manager.status(&handle).await?;
                    if let Some(container) = status.containers.first() {
                        if matches!(
                            container.state,
                            ContainerRuntimeState::Exited | ContainerRuntimeState::Unknown
                        ) {
                            return Err(FlameError::InvalidState(format!(
                                "CRI application container exited before readiness: exit_code={}, reason={}, message={}",
                                container.exit_code, container.reason, container.message
                            )));
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            tokio::select! {
                result = instance_client.connect() => result,
                result = monitor => result,
            }
        })
        .await
        .map_err(|_| FlameError::Network("CRI instance startup timed out after 30s".to_string()))
        .and_then(|result| result);

        if let Err(primary) = readiness {
            let cleanup = manager.delete(&handle).await.err();
            return Err(with_cleanup(primary, cleanup));
        }
        tracing::debug!(
            executor_id = %executor.id,
            phase = "instance_uds_readiness",
            elapsed_ms = readiness_started.elapsed().as_secs_f64() * 1000.0,
            "CRI shim startup phase completed"
        );

        directory_guard.disarm();
        self.manager = Some(manager);
        self.handle = Some(handle);
        self.instance_client = Some(instance_client);
        self.work_dir = Some(work_dir);
        tracing::debug!(
            executor_id = %executor.id,
            phase = "total",
            elapsed_ms = create_started.elapsed().as_secs_f64() * 1000.0,
            "CRI shim startup completed"
        );
        Ok(())
    }
}

fn validate_recovery_status(
    executor: &Executor,
    status: &cri_rs::WorkloadStatus,
) -> Result<(), FlameError> {
    if status.labels.get(cri_rs::LABEL_APPLICATION) != Some(&executor.application)
        || status.labels.get(cri_rs::LABEL_EXECUTOR_ID) != Some(&executor.id)
        || status
            .labels
            .get(cri_rs::LABEL_MANAGED_BY)
            .map(String::as_str)
            != Some(cri_rs::MANAGED_BY_EXECUTOR_MANAGER)
    {
        return Err(FlameError::InvalidState(format!(
            "surviving CRI workload does not belong to executor <{}> and application <{}>",
            executor.id, executor.application
        )));
    }
    if !status.healthy()
        || status.containers.len() != 1
        || status.containers[0].name != "application"
    {
        return Err(FlameError::InvalidState(format!(
            "surviving CRI executor <{}> is not a healthy application service",
            executor.id
        )));
    }
    // CRI status does not expose the original CUDA environment or CDI request.
    // Physical ownership comes from the manager's restored assignment map.
    if executor.resreq.gpu < 0
        || executor
            .assignments
            .get(crate::devices::GPU)
            .map_or(0, |assignment| assignment.devices().len())
            != executor.resreq.gpu as usize
    {
        return Err(FlameError::InvalidState(format!(
            "restored device assignment does not match executor <{}> GPU request",
            executor.id
        )));
    }
    Ok(())
}

#[async_trait]
impl Shim for CriShim {
    async fn create_instance(
        &mut self,
        app_manager: Arc<ApplicationManager>,
    ) -> Result<(), FlameError> {
        self.create(&app_manager).await
    }

    async fn on_instance_create(&mut self) -> Result<(), FlameError> {
        self.instance_client
            .as_mut()
            .ok_or_else(|| FlameError::InvalidState("CRI instance is not created".into()))?
            .on_instance_create()
            .await
    }

    async fn on_session_enter(
        &mut self,
        context: &SessionContext,
    ) -> Result<super::SessionEnterResponse, FlameError> {
        if context.volumes != self.executor.volumes {
            return Err(FlameError::InvalidState(
                "retained CRI services require the same volume mounts; release required".into(),
            ));
        }
        self.instance_client
            .as_mut()
            .ok_or_else(|| FlameError::InvalidState("CRI instance is not created".to_string()))?
            .on_session_enter(context)
            .await
    }

    async fn on_task_invoke(
        &mut self,
        context: &TaskContext,
    ) -> Result<super::TaskInvokeResponse, FlameError> {
        self.instance_client
            .as_mut()
            .ok_or_else(|| FlameError::InvalidState("CRI instance is not created".to_string()))?
            .on_task_invoke(context)
            .await
    }

    async fn on_session_leave(
        &mut self,
    ) -> Result<HashMap<String, common::apis::VolumeMount>, FlameError> {
        self.instance_client
            .as_mut()
            .ok_or_else(|| FlameError::InvalidState("CRI instance is not created".to_string()))?
            .on_session_leave()
            .await?;
        // Creation-time mounts remain owned by the retained container.
        Ok(self.executor.volumes.clone())
    }

    async fn destroy_instance(&mut self) -> Result<(), FlameError> {
        validate_path_component(&self.executor.id)?;
        let graceful = async {
            if self.instance_client.is_none() {
                // A cleanup-only shim can reconnect a surviving service without
                // restoring its application context or recreating the workload.
                let socket = Path::new(WORK_ROOT)
                    .join(&self.executor.id)
                    .join(INSTANCE_SOCKET);
                if ready_file(&socket).exists() {
                    let mut client = GrpcShim::new_at(&socket)?;
                    client.connect().await?;
                    // Retain the client's once-only notification state if runtime
                    // deletion fails and Releasing retries cleanup.
                    self.instance_client = Some(client);
                }
            }
            if let Some(client) = self.instance_client.as_mut() {
                client.destroy_instance().await?;
            }
            Ok::<(), FlameError>(())
        };
        if let Err(error) = graceful.await {
            tracing::warn!(executor_id = %self.executor.id, %error, "CRI graceful teardown failed; deleting runtime");
        }
        let result =
            if let (Some(manager), Some(handle)) = (self.manager.as_mut(), self.handle.as_ref()) {
                manager.delete(handle).await
            } else {
                destroy_persisted_instance(&self.executor.id).await
            };
        result?;
        // The runtime must be gone before NodeUnpublish can retire its sources.
        let root = volume_root();
        if self.volume_manager.is_none() && root.exists() {
            let endpoints = self
                .executor
                .context
                .as_ref()
                .map(|context| context.cluster.executors.volumes.clone())
                .unwrap_or_default();
            self.volume_manager = Some(VolumeManager::prepare(&root, &endpoints).await?);
        }
        if let Some(manager) = &self.volume_manager {
            manager.cleanup(&self.executor.id).await?;
        }
        self.volume_mounts.clear();
        self.handle = None;
        self.manager = None;
        self.instance_client = None;
        let work_dir = self
            .work_dir
            .take()
            .unwrap_or_else(|| Path::new(WORK_ROOT).join(&self.executor.id));
        cleanup_directory(&work_dir);
        Ok(())
    }
}

async fn destroy_persisted_instance(executor_id: &str) -> Result<(), FlameError> {
    validate_path_component(executor_id)?;
    let filter = WorkloadFilter::new(executor_id.to_string())?;
    let mut manager = WorkloadManager::connect().await?;
    let handles = manager.list_workload(&filter).await?;
    let mut errors = Vec::new();
    for handle in handles {
        if let Err(error) = manager.delete(&handle).await {
            errors.push(error.to_string());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(FlameError::Internal(format!(
            "failed to destroy persisted CRI executor <{}>: {}",
            executor_id,
            errors.join("; ")
        )))
    }
}

fn append_volume_mounts(
    mounts: &mut Vec<Mount>,
    publications: &[Publication],
) -> Result<(), FlameError> {
    for publication in publications {
        let destination = Path::new(&publication.mount.mount_path);
        if mounts.iter().any(|mount| {
            let existing = Path::new(&mount.container_path);
            destination.starts_with(existing) || existing.starts_with(destination)
        }) {
            return Err(FlameError::InvalidConfig(
                "session volume overlaps a CRI runtime or installation mount".into(),
            ));
        }
        mounts.push(Mount {
            host_path: publication.target.to_string_lossy().into_owned(),
            container_path: publication.mount.mount_path.clone(),
            readonly: publication.mount.read_only,
        });
    }
    Ok(())
}

fn with_cleanup(primary: FlameError, cleanup: Option<FlameError>) -> FlameError {
    match cleanup {
        Some(cleanup) => FlameError::Internal(format!("{primary}; CRI rollback failed: {cleanup}")),
        None => primary,
    }
}

struct DirectoryGuard {
    path: PathBuf,
    armed: bool,
}

impl DirectoryGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DirectoryGuard {
    fn drop(&mut self) {
        if self.armed {
            cleanup_directory(&self.path);
        }
    }
}

fn validate_inputs(executor: &Executor, app: &ApplicationContext) -> Result<(), FlameError> {
    if app.image.as_deref().is_none_or(str::is_empty) {
        return Err(FlameError::InvalidConfig(format!(
            "CRI application <{}> requires an image",
            app.name
        )));
    }
    let context = executor.context.as_ref().ok_or_else(|| {
        FlameError::InvalidState("CRI executor is missing cluster context".to_string())
    })?;
    reject_loopback_endpoint(&context.cluster.endpoint, "cluster")?;
    if let Some(cache) = context.cache.as_ref() {
        reject_loopback_endpoint(&cache.endpoint, "cache")?;
    }
    validate_path_component(&executor.id)
}

/// Apply manager-produced launch settings after application/installation defaults.
fn apply_assignments(
    assignments: &DeviceAssignments,
    env: &mut BTreeMap<String, String>,
) -> Result<Vec<String>, FlameError> {
    let mut assigned_envs = BTreeMap::new();
    let mut cdi = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let ordered: BTreeMap<_, _> = assignments.iter().collect();
    for assignment in ordered.values() {
        for (key, value) in &assignment.envs {
            if let Some(previous) = assigned_envs.insert(key.clone(), value.clone()) {
                if previous != *value {
                    return Err(FlameError::InvalidConfig(format!(
                        "device assignments conflict on environment variable '{key}'"
                    )));
                }
            }
        }
        // Preserve each manager's device order (and therefore local ordinal mapping).
        for device in &assignment.cdi {
            if seen.insert(device.clone()) {
                cdi.push(device.clone());
            }
        }
    }
    env.extend(assigned_envs);
    Ok(cdi)
}

fn merge_install_environment(
    environment: &mut BTreeMap<String, String>,
    installed: &HashMap<String, String>,
) {
    for (key, value) in installed {
        if matches!(key.as_str(), "PATH" | "PYTHONPATH" | "LD_LIBRARY_PATH") {
            environment
                .entry(key.clone())
                .and_modify(|current| *current = format!("{value}:{current}"))
                .or_insert_with(|| value.clone());
        } else {
            environment
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
}

fn installation_target(work_dir: &Path, kind: InstallationMountKind) -> PathBuf {
    match kind {
        InstallationMountKind::Release => work_dir.join("installation"),
        InstallationMountKind::PythonRuntime => work_dir.join("runtime/site-packages"),
        InstallationMountKind::UvCache => work_dir.join("cache/uv"),
        InstallationMountKind::PipCache => work_dir.join("cache/pip"),
    }
}

fn container_mounts(
    work_dir: &Path,
    installation: &ApplicationInstallation,
) -> Result<Vec<Mount>, FlameError> {
    let mut mounts = vec![Mount {
        host_path: work_dir.to_string_lossy().to_string(),
        container_path: work_dir.to_string_lossy().to_string(),
        readonly: false,
    }];
    for installation_mount in &installation.mounts {
        let target = installation_target(work_dir, installation_mount.kind);
        fs::create_dir_all(&target).map_err(|error| {
            FlameError::Storage(format!(
                "failed to create CRI installation mount target <{}>: {error}",
                target.display()
            ))
        })?;
        mounts.push(Mount {
            host_path: installation_mount.host_path.to_string_lossy().to_string(),
            container_path: target.to_string_lossy().to_string(),
            readonly: installation_mount.readonly,
        });
    }
    Ok(mounts)
}

fn rebase_install_environment(
    installation: &ApplicationInstallation,
    mounts: &[Mount],
) -> HashMap<String, String> {
    fn rebase_path(value: &str, mounts: &[Mount]) -> Option<String> {
        let value = Path::new(value);
        mounts.iter().skip(1).find_map(|mount| {
            value
                .strip_prefix(Path::new(&mount.host_path))
                .ok()
                .map(|suffix| {
                    let target = Path::new(&mount.container_path);
                    if suffix.as_os_str().is_empty() {
                        target.to_string_lossy().to_string()
                    } else {
                        target.join(suffix).to_string_lossy().to_string()
                    }
                })
        })
    }

    installation
        .env_vars
        .iter()
        .filter_map(|(key, value)| {
            let value = match key.as_str() {
                "PATH" | "PYTHONPATH" | "LD_LIBRARY_PATH" => {
                    let paths = value
                        .split(':')
                        .filter_map(|path| rebase_path(path, mounts))
                        .collect::<Vec<_>>();
                    (!paths.is_empty()).then(|| paths.join(":"))
                }
                "FLAME_APP_DIR" | "UV_CACHE_DIR" | "PIP_CACHE_DIR" => rebase_path(value, mounts),
                _ => Some(value.clone()),
            }?;
            Some((key.clone(), value))
        })
        .collect()
}

fn expand_container_environment(
    value: &str,
    environment: &BTreeMap<String, String>,
) -> Result<String, FlameError> {
    shellexpand::env_with_context(value, |key| {
        environment
            .get(key)
            .cloned()
            .map(Some)
            .ok_or_else(|| format!("environment variable <{key}> is not set in the CRI container"))
    })
    .map(|expanded| expanded.into_owned())
    .map_err(|error| FlameError::InvalidConfig(error.cause))
}

fn reject_loopback_endpoint(endpoint: &str, endpoint_kind: &str) -> Result<(), FlameError> {
    let url = Url::parse(endpoint).map_err(|error| {
        FlameError::InvalidConfig(format!(
            "invalid {endpoint_kind} endpoint <{endpoint}>: {error}"
        ))
    })?;
    let host = url.host_str().ok_or_else(|| {
        FlameError::InvalidConfig(format!("{endpoint_kind} endpoint <{endpoint}> has no host"))
    })?;
    let normalized_host = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = normalized_host.eq_ignore_ascii_case("localhost")
        || normalized_host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    if loopback {
        Err(FlameError::InvalidConfig(format!(
            "{endpoint_kind} endpoint <{endpoint}> is loopback and unreachable from a CRI sandbox"
        )))
    } else {
        Ok(())
    }
}

fn build_environment(
    application: &HashMap<String, String>,
    cluster_endpoint: &str,
    cache_endpoint: Option<&str>,
    socket: &Path,
    log_level: &str,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from_iter(application.clone());
    env.insert(RUST_LOG.to_string(), log_level.to_string());
    env.insert(FLAME_LOG.to_string(), log_level.to_string());
    env.insert(
        FLAME_INSTANCE_ENDPOINT.to_string(),
        socket.to_string_lossy().to_string(),
    );
    env.insert(FLAME_ENDPOINT.to_string(), cluster_endpoint.to_string());
    if let Some(endpoint) = cache_endpoint {
        env.insert(FLAME_CACHE_ENDPOINT.to_string(), endpoint.to_string());
    }
    env
}

fn endpoint_ca_files(context: &FlameClusterContext) -> Vec<&str> {
    let mut files = Vec::new();
    if let Some(ca_file) = context
        .cluster
        .tls
        .as_ref()
        .and_then(|tls| tls.ca_file.as_deref())
    {
        files.push(ca_file);
    }
    if let Some(ca_file) = context
        .cache
        .as_ref()
        .and_then(|cache| cache.tls.as_ref())
        .and_then(|tls| tls.ca_file.as_deref())
    {
        if !files.contains(&ca_file) {
            files.push(ca_file);
        }
    }
    files
}

fn stage_ca_bundle(sources: &[&str], target: &Path) -> Result<(), FlameError> {
    let mut bundle = Vec::new();
    for source in sources {
        let certificate = fs::read(source).map_err(|error| {
            FlameError::Storage(format!(
                "failed to read CRI endpoint CA file <{source}>: {error}"
            ))
        })?;
        if !bundle.is_empty() && !bundle.ends_with(b"\n") {
            bundle.push(b'\n');
        }
        bundle.extend_from_slice(&certificate);
    }
    fs::write(target, bundle).map_err(|error| {
        FlameError::Storage(format!(
            "failed to stage CRI endpoint CA bundle <{}>: {error}",
            target.display()
        ))
    })
}

fn workload_name(application: &str, executor_id: &str) -> String {
    format!("{application}-{executor_id}")
}

fn validate_path_component(value: &str) -> Result<(), FlameError> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
    {
        Err(FlameError::InvalidConfig(format!(
            "invalid executor ID for CRI work directory: <{value}>"
        )))
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn prepare_executor_directory(executor_id: &str) -> Result<(PathBuf, i64, i64), FlameError> {
    let root = Path::new(WORK_ROOT);
    fs::create_dir_all(root)?;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let work_dir = root.join(executor_id);
    fs::create_dir(&work_dir).map_err(|error| {
        FlameError::Storage(format!(
            "failed to create private CRI work directory <{}>: {error}",
            work_dir.display()
        ))
    })?;
    fs::set_permissions(&work_dir, fs::Permissions::from_mode(0o700))?;
    let metadata = fs::symlink_metadata(&work_dir)?;
    Ok((
        work_dir,
        i64::from(metadata.uid()),
        i64::from(metadata.gid()),
    ))
}

#[cfg(not(unix))]
fn prepare_executor_directory(_executor_id: &str) -> Result<(PathBuf, i64, i64), FlameError> {
    Err(FlameError::InvalidConfig(
        "CRI shim requires a Unix platform".to_string(),
    ))
}

fn remove_stale_socket(socket: &Path) -> Result<(), FlameError> {
    match fs::symlink_metadata(socket) {
        Ok(metadata) if metadata.is_dir() => Err(FlameError::InvalidState(format!(
            "stale Instance path <{}> is a directory",
            socket.display()
        ))),
        Ok(_) => fs::remove_file(socket).map_err(FlameError::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(FlameError::from(error)),
    }
}

fn cleanup_directory(path: &Path) {
    if let Err(error) = fs::remove_dir_all(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                "failed to remove CRI executor directory <{}>: {}",
                path.display(),
                error
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::DeviceManager;
    use common::apis::{ExecutorState, ResourceRequirement, Shim as ShimType};
    use tempfile::tempdir;

    fn test_executor() -> Executor {
        Executor {
            id: "executor-1".to_string(),
            application: "test-app".to_string(),
            resreq: ResourceRequirement::default(),
            node: "node-1".to_string(),
            shim: ShimType::Cri,
            session: None,
            task: None,
            context: None,
            app_mgr: None,
            dev_mgr: None,
            shim_instance: None,
            volumes: Default::default(),
            assignments: Default::default(),
            state: ExecutorState::Idle,
        }
    }

    fn test_app() -> ApplicationContext {
        ApplicationContext {
            name: "test-app".to_string(),
            shim: ShimType::Cri,
            image: Some("example/image:latest".to_string()),
            command: None,
            arguments: vec![],
            working_directory: None,
            environments: HashMap::new(),
            url: None,
            installer: None,
        }
    }

    #[tokio::test]
    async fn cri_entry_uses_initial_session_mounts_and_rejects_changes() {
        let context = SessionContext {
            resolved_volumes: Default::default(),
            volume_sources: Default::default(),
            volumes: HashMap::from([(
                "workspace".into(),
                common::apis::VolumeMount {
                    mount_path: "/workspace".into(),
                    read_only: true,
                },
            )]),
            session_id: "session".into(),
            application: test_app(),
            common_data: None,
            tokens: Default::default(),
            batch_size: 1,
        };
        let mut executor = test_executor();
        assert!(executor.volumes.is_empty());
        executor.session = Some(context.clone());
        let shim = CriShim::new_ptr(&executor, Some(&context.application));
        // Matching the captured session map reaches the normal connection check.
        let error = await_ptr!(shim)
            .on_session_enter(&context)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("CRI instance is not created"));
        let mut changed = context;
        changed.volumes.get_mut("workspace").unwrap().mount_path = "/other".into();
        let error = await_ptr!(shim)
            .on_session_enter(&changed)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("require the same volume mounts"));
    }

    fn recovery_status(executor: &Executor) -> cri_rs::WorkloadStatus {
        cri_rs::WorkloadStatus {
            sandbox_id: "sandbox-1".into(),
            labels: HashMap::from([
                (cri_rs::LABEL_EXECUTOR_ID.into(), executor.id.clone()),
                (
                    cri_rs::LABEL_APPLICATION.into(),
                    executor.application.clone(),
                ),
                (
                    cri_rs::LABEL_MANAGED_BY.into(),
                    cri_rs::MANAGED_BY_EXECUTOR_MANAGER.into(),
                ),
            ]),
            state: cri_rs::SandboxState::Ready,
            created_at: chrono::Utc::now(),
            containers: vec![cri_rs::ContainerStatus {
                id: "container-1".into(),
                sandbox_id: "sandbox-1".into(),
                name: "application".into(),
                image: "example/image:latest".into(),
                image_ref: "sha256:example".into(),
                state: ContainerRuntimeState::Running,
                created_at: chrono::Utc::now(),
                started_at: Some(chrono::Utc::now()),
                finished_at: None,
                exit_code: 0,
                reason: String::new(),
                message: String::new(),
            }],
        }
    }

    #[test]
    fn recovery_requires_a_healthy_application_with_matching_ownership() {
        let executor = test_executor();
        let status = recovery_status(&executor);
        validate_recovery_status(&executor, &status).unwrap();
        for label in [
            cri_rs::LABEL_APPLICATION,
            cri_rs::LABEL_EXECUTOR_ID,
            cri_rs::LABEL_MANAGED_BY,
        ] {
            let mut foreign = status.clone();
            foreign.labels.insert(label.into(), "foreign".into());
            assert!(validate_recovery_status(&executor, &foreign).is_err());
        }
        let mut exited = status.clone();
        exited.containers[0].state = ContainerRuntimeState::Exited;
        assert!(validate_recovery_status(&executor, &exited).is_err());
        let mut unexpected = status.clone();
        unexpected.containers[0].name = "another-service".into();
        assert!(validate_recovery_status(&executor, &unexpected).is_err());
        let mut duplicate = status.clone();
        duplicate.containers.push(status.containers[0].clone());
        assert!(validate_recovery_status(&executor, &duplicate).is_err());
        let mut unready = status;
        unready.state = cri_rs::SandboxState::NotReady;
        assert!(validate_recovery_status(&executor, &unready).is_err());
    }

    #[test]
    fn recovery_does_not_adopt_gpu_workloads_without_restored_assignments() {
        let mut executor = test_executor();
        executor.resreq.gpu = 1;
        assert!(validate_recovery_status(&executor, &recovery_status(&executor)).is_err());
        let assignment = crate::devices::DeviceAssignment::new(vec!["GPU-restored".into()]);
        executor
            .assignments
            .insert(crate::devices::GPU.into(), assignment.clone());
        validate_recovery_status(&executor, &recovery_status(&executor)).unwrap();
        executor.resreq.gpu = 2;
        assert!(validate_recovery_status(&executor, &recovery_status(&executor)).is_err());
    }

    #[test]
    fn assigned_gpus_are_injected_into_the_application_image() {
        let gpu_workdir = tempfile::tempdir().unwrap();
        let allocator = crate::devices::gpu::GpuManager::new()
            .with_workdir(gpu_workdir.path())
            .with_inventory(vec!["GPU-b".into(), "GPU-a".into()])
            .unwrap();
        let mut executor = test_executor();
        executor.resreq.gpu = 2;
        executor.assignments.insert(
            crate::devices::GPU.to_string(),
            allocator
                .allocate(&crate::devices::test_executor(
                    (common::apis::ResourceRequirement {
                        gpu: 2,
                        ..Default::default()
                    })
                    .clone(),
                ))
                .unwrap(),
        );
        let mut env = BTreeMap::from([
            ("CUDA_VISIBLE_DEVICES".into(), "7".into()),
            ("NVIDIA_VISIBLE_DEVICES".into(), "all".into()),
        ]);
        let devices = apply_assignments(&executor.assignments, &mut env).unwrap();
        assert_eq!(devices, ["nvidia.com/gpu=GPU-b", "nvidia.com/gpu=GPU-a"]);
        assert_eq!(env["CUDA_VISIBLE_DEVICES"], "GPU-b,GPU-a");
        assert_eq!(env["NVIDIA_VISIBLE_DEVICES"], "void");
    }

    #[test]
    fn cpu_image_does_not_inject_gpus_or_inherit_visibility() {
        let mut env = BTreeMap::from([
            ("CUDA_VISIBLE_DEVICES".into(), "0".into()),
            ("NVIDIA_VISIBLE_DEVICES".into(), "all".into()),
        ]);
        let gpu_workdir = tempfile::tempdir().unwrap();
        let allocator = crate::devices::gpu::GpuManager::new()
            .with_workdir(gpu_workdir.path())
            .with_inventory(vec![])
            .unwrap();
        let assignments = HashMap::from([(
            crate::devices::GPU.into(),
            allocator
                .allocate(&crate::devices::test_executor(
                    (common::apis::ResourceRequirement {
                        gpu: 0,
                        ..Default::default()
                    })
                    .clone(),
                ))
                .unwrap(),
        )]);
        assert!(apply_assignments(&assignments, &mut env)
            .unwrap()
            .is_empty());
        assert_eq!(env["CUDA_VISIBLE_DEVICES"], "");
        assert_eq!(env["NVIDIA_VISIBLE_DEVICES"], "void");
    }

    #[test]
    fn generic_assignments_merge_envs_and_cdi_and_reject_conflicts_atomically() {
        let gpu_workdir = tempfile::tempdir().unwrap();
        let allocator = crate::devices::gpu::GpuManager::new()
            .with_workdir(gpu_workdir.path())
            .with_inventory(vec![])
            .unwrap();
        let mut first = allocator
            .allocate(&crate::devices::test_executor(
                (common::apis::ResourceRequirement {
                    gpu: 0,
                    ..Default::default()
                })
                .clone(),
            ))
            .unwrap();
        first.envs = HashMap::from([("DEVICE_MODE".into(), "first".into())]);
        first.cdi = vec!["vendor.example/device=a".into()];
        let mut second = allocator
            .allocate(&crate::devices::test_executor(
                (common::apis::ResourceRequirement {
                    gpu: 0,
                    ..Default::default()
                })
                .clone(),
            ))
            .unwrap();
        second.envs = HashMap::from([("OTHER_DEVICE".into(), "second".into())]);
        second.cdi = vec![
            "vendor.example/device=b".into(),
            "vendor.example/device=a".into(),
        ];
        let mut assignments = HashMap::from([("first".into(), first), ("second".into(), second)]);
        let mut env = BTreeMap::from([("DEVICE_MODE".into(), "app-default".into())]);
        assert_eq!(
            apply_assignments(&assignments, &mut env).unwrap(),
            ["vendor.example/device=a", "vendor.example/device=b"]
        );
        assert_eq!(env["DEVICE_MODE"], "first");
        assert_eq!(env["OTHER_DEVICE"], "second");
        assignments
            .get_mut("second")
            .unwrap()
            .envs
            .insert("DEVICE_MODE".into(), "conflict".into());
        let before = env.clone();
        assert!(apply_assignments(&assignments, &mut env).is_err());
        assert_eq!(env, before);
    }

    #[test]
    fn disabled_device_managers_preserve_environment_and_request_no_cdi() {
        let mut env = BTreeMap::from([("DEVICE_MODE".into(), "app-default".into())]);
        let before = env.clone();
        assert!(apply_assignments(&DeviceAssignments::default(), &mut env)
            .unwrap()
            .is_empty());
        assert_eq!(env, before);
    }

    #[tokio::test]
    async fn service_creation_validates_recovery_identity_without_application_context() {
        let mut executor = test_executor();
        executor.id = "../executor".into();
        let shim = CriShim::new_ptr(&executor, None);
        let error = await_ptr!(shim)
            .create_instance(Arc::new(ApplicationManager::new().unwrap()))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("invalid executor ID"));
    }

    fn publication(destination: &str, read_only: bool) -> Publication {
        let volume = Volume::new(common::apis::VolumeAttributes {
            name: "workspace".into(),
            driver: "nfs".into(),
            parameters: HashMap::new(),
            capacity_bytes: None,
            read_only: false,
        });
        serde_json::from_value(serde_json::json!({
            "volume": volume,
            "endpoint": "unix:///csi/nfs.sock",
            "target": "/var/flame/volumes/cri/targets/executor-1/workspace",
            "mount": {"mount_path": destination, "read_only": read_only},
        }))
        .unwrap()
    }

    #[test]
    fn cri_creation_mounts_published_sources_with_requested_access() {
        for read_only in [false, true] {
            let publication = publication("/mnt/workspace", read_only);
            let mut mounts = Vec::new();
            append_volume_mounts(&mut mounts, std::slice::from_ref(&publication)).unwrap();
            assert_eq!(
                mounts,
                vec![Mount {
                    host_path: publication.target.to_string_lossy().into_owned(),
                    container_path: "/mnt/workspace".into(),
                    readonly: read_only,
                }]
            );
        }
    }

    #[test]
    fn cri_creation_rejects_volume_overlap_with_runtime_mounts() {
        for destination in ["/runtime", "/runtime/socket", "/runtime/socket/data"] {
            let original = vec![Mount {
                host_path: "/executor".into(),
                container_path: "/runtime/socket".into(),
                readonly: false,
            }];
            let mut mounts = original.clone();
            assert!(append_volume_mounts(&mut mounts, &[publication(destination, false)]).is_err());
            assert_eq!(mounts, original);
        }
    }

    #[test]
    fn cri_mounts_installation_at_executor_local_paths() {
        let temp = tempdir().unwrap();
        let work_dir = temp.path().join("executor");
        let release = temp.path().join("releases/hash");
        let installation = ApplicationInstallation {
            env_vars: HashMap::new(),
            mounts: vec![
                crate::appmgr::InstallationMount {
                    host_path: release.clone(),
                    kind: InstallationMountKind::Release,
                    readonly: true,
                },
                crate::appmgr::InstallationMount {
                    host_path: temp.path().join("lib/python3.12/site-packages"),
                    kind: InstallationMountKind::PythonRuntime,
                    readonly: true,
                },
                crate::appmgr::InstallationMount {
                    host_path: temp.path().join("cache/uv"),
                    kind: InstallationMountKind::UvCache,
                    readonly: false,
                },
                crate::appmgr::InstallationMount {
                    host_path: temp.path().join("cache/pip"),
                    kind: InstallationMountKind::PipCache,
                    readonly: false,
                },
            ],
        };

        let mounts = container_mounts(&work_dir, &installation).unwrap();

        assert_eq!(mounts.len(), 5);
        assert!(!mounts[0].readonly);
        assert!(mounts[1].readonly);
        assert_eq!(mounts[1].host_path, release.to_string_lossy());
        assert_eq!(
            mounts[1].container_path,
            work_dir.join("installation").to_string_lossy()
        );
        assert!(mounts[2].readonly);
        assert!(!mounts[3].readonly);
        assert!(!mounts[4].readonly);
        assert_eq!(
            mounts[3].container_path,
            work_dir.join("cache/uv").to_string_lossy()
        );
        assert_eq!(
            mounts[4].container_path,
            work_dir.join("cache/pip").to_string_lossy()
        );
    }

    #[test]
    fn cri_rebases_installed_environment_and_uses_pod_caches() {
        let temp = tempdir().unwrap();
        let work_dir = temp.path().join("executor");
        let release = temp.path().join("releases/hash");
        let runtime = temp.path().join("lib/python3.12/site-packages");
        let uv_cache = temp.path().join("cache/uv");
        let pip_cache = temp.path().join("cache/pip");
        let mut environment = BTreeMap::from([
            ("PYTHONPATH".to_string(), "/application/path".to_string()),
            ("PATH".to_string(), "/usr/local/bin".to_string()),
        ]);
        let installation = ApplicationInstallation {
            env_vars: HashMap::from([
                (
                    "PYTHONPATH".to_string(),
                    format!(
                        "{}/deps:{}/src:{}:/application/path",
                        release.display(),
                        release.display(),
                        runtime.display()
                    ),
                ),
                (
                    "PATH".to_string(),
                    format!("{}/deps/bin:/usr/bin", release.display()),
                ),
                ("FLAME_PYTHON_VERSION".to_string(), "3.12".to_string()),
                (
                    "UV_CACHE_DIR".to_string(),
                    uv_cache.to_string_lossy().to_string(),
                ),
                (
                    "PIP_CACHE_DIR".to_string(),
                    pip_cache.to_string_lossy().to_string(),
                ),
            ]),
            mounts: vec![
                crate::appmgr::InstallationMount {
                    host_path: release,
                    kind: InstallationMountKind::Release,
                    readonly: true,
                },
                crate::appmgr::InstallationMount {
                    host_path: runtime,
                    kind: InstallationMountKind::PythonRuntime,
                    readonly: true,
                },
                crate::appmgr::InstallationMount {
                    host_path: uv_cache,
                    kind: InstallationMountKind::UvCache,
                    readonly: false,
                },
                crate::appmgr::InstallationMount {
                    host_path: pip_cache,
                    kind: InstallationMountKind::PipCache,
                    readonly: false,
                },
            ],
        };
        let mounts = container_mounts(&work_dir, &installation).unwrap();
        let installed = rebase_install_environment(&installation, &mounts);

        merge_install_environment(&mut environment, &installed);

        assert_eq!(
            environment["PYTHONPATH"],
            format!(
                "{0}/installation/deps:{0}/installation/src:{0}/runtime/site-packages:/application/path",
                work_dir.display()
            )
        );
        assert_eq!(
            environment["PATH"],
            format!(
                "{}/installation/deps/bin:/usr/local/bin",
                work_dir.display()
            )
        );
        assert_eq!(environment["FLAME_PYTHON_VERSION"], "3.12");
        assert_eq!(
            environment["UV_CACHE_DIR"],
            work_dir.join("cache/uv").to_string_lossy()
        );
        assert_eq!(
            environment["PIP_CACHE_DIR"],
            work_dir.join("cache/pip").to_string_lossy()
        );
        assert!(!environment.values().any(|value| value.contains("/usr/bin")));
    }

    #[test]
    fn cri_expands_commands_only_from_container_environment() {
        let environment = BTreeMap::from([
            ("FLAME_HOME".to_string(), "/opt/flame".to_string()),
            ("FLAME_PYTHON_VERSION".to_string(), "3.12".to_string()),
        ]);

        assert_eq!(
            expand_container_environment("${FLAME_HOME}/bin/uv", &environment).unwrap(),
            "/opt/flame/bin/uv"
        );
        assert_eq!(
            expand_container_environment("python${FLAME_PYTHON_VERSION}", &environment).unwrap(),
            "python3.12"
        );
        assert!(expand_container_environment("$HOST_ONLY_VALUE", &environment).is_err());
    }

    #[test]
    fn cri_rebase_requires_a_path_component_boundary() {
        let temp = tempdir().unwrap();
        let work_dir = temp.path().join("executor");
        let uv_cache = temp.path().join("cache/uv");
        let installation = ApplicationInstallation {
            env_vars: HashMap::from([(
                "UV_CACHE_DIR".to_string(),
                format!("{}-other", uv_cache.display()),
            )]),
            mounts: vec![crate::appmgr::InstallationMount {
                host_path: uv_cache,
                kind: InstallationMountKind::UvCache,
                readonly: false,
            }],
        };
        let mounts = container_mounts(&work_dir, &installation).unwrap();

        assert!(rebase_install_environment(&installation, &mounts).is_empty());
    }

    #[test]
    fn cri_stages_cluster_and_cache_ca_as_one_trust_bundle() {
        let temp = tempdir().unwrap();
        let cluster_ca = temp.path().join("cluster.crt");
        let cache_ca = temp.path().join("cache.crt");
        let bundle = temp.path().join("bundle.crt");
        fs::write(&cluster_ca, "cluster-ca").unwrap();
        fs::write(&cache_ca, "cache-ca\n").unwrap();

        stage_ca_bundle(
            &[cluster_ca.to_str().unwrap(), cache_ca.to_str().unwrap()],
            &bundle,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(bundle).unwrap(),
            "cluster-ca\ncache-ca\n"
        );
    }

    #[test]
    fn workload_name_includes_application_and_executor() {
        assert_eq!(
            workload_name("image-classifier", "executor-123"),
            "image-classifier-executor-123"
        );
    }

    #[test]
    fn loopback_cluster_and_cache_endpoints_are_rejected() {
        for endpoint in [
            "grpc://127.0.0.1:9090",
            "grpc://[::1]:9090",
            "grpc://localhost:9090",
        ] {
            assert!(reject_loopback_endpoint(endpoint, "cache").is_err());
        }
        let cluster_error =
            reject_loopback_endpoint("http://127.0.0.1:8080", "cluster").unwrap_err();
        assert!(cluster_error.to_string().contains("cluster endpoint"));
        assert!(reject_loopback_endpoint("grpc://10.0.0.10:9090", "cache").is_ok());
        assert!(reject_loopback_endpoint("grpcs-proxy://cache.example:443", "cache").is_ok());
    }

    #[test]
    fn executor_id_must_be_one_path_component() {
        assert!(validate_path_component("executor-1").is_ok());
        assert!(validate_path_component("../executor").is_err());
        assert!(validate_path_component("executor/child").is_err());
    }

    #[test]
    fn cri_environment_exposes_container_reachable_session_manager() {
        let env = build_environment(
            &HashMap::new(),
            "http://session-manager.flame:8080",
            Some("grpc://cache.example:9090"),
            Path::new("/var/lib/flame/executors/e/instance.sock"),
            "info",
        );
        assert_eq!(
            env.get(FLAME_ENDPOINT).map(String::as_str),
            Some("http://session-manager.flame:8080")
        );
        assert_eq!(
            env.get(FLAME_CACHE_ENDPOINT).map(String::as_str),
            Some("grpc://cache.example:9090")
        );
    }

    #[test]
    fn directory_guard_removes_partial_create_directory() {
        let root = tempdir().unwrap();
        let work_dir = root.path().join("executor");
        fs::create_dir(&work_dir).unwrap();
        {
            let _guard = DirectoryGuard::new(work_dir.clone());
        }
        assert!(!work_dir.exists());
    }
}
