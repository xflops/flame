/*
Copyright 2025 Flame Authors.

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
 */

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;

use tokio::sync::mpsc;

use common::apis::ExecutorState;
use common::{ctx::FlameClusterContext, FlameError};
use stdng::{lock_ptr, new_ptr, MutexPtr};

use crate::appmgr::ApplicationManager;
use crate::client::BackendClient;
use crate::devices::DeviceManagers;
use crate::executor::{self, Executor, ExecutorPtr};
use crate::shims;
use crate::stream_handler::StreamHandler;

pub enum ExecutorMessage {
    Update(Executor),
}

#[derive(Clone)]
pub struct ExecutorManager {
    pub(crate) ctx: FlameClusterContext,
    pub(crate) executors: MutexPtr<HashMap<String, ExecutorPtr>>,
    pub(crate) client: BackendClient,
    app_mgr: Arc<ApplicationManager>,
    pub(crate) dev_mgr: Arc<DeviceManagers>,
}

impl ExecutorManager {
    pub async fn new(ctx: &FlameClusterContext) -> Result<Self, FlameError> {
        let socket_dir = shims::get_socket_dir();
        fs::create_dir_all(&socket_dir).map_err(|e| {
            FlameError::Internal(format!(
                "failed to create shim socket directory {}: {e}",
                socket_dir.display()
            ))
        })?;

        let dev_mgr = Arc::new(DeviceManagers::load(
            &ctx.cluster.executors.devices,
            &ctx.cluster.executors.system_resource,
        )?);
        let client = BackendClient::new(ctx).await?;

        let cache_tls = match &ctx.cache {
            Some(cache) => match &cache.tls {
                Some(tls) => Some(tls.client_tls_config()?),
                None => None,
            },
            None => None,
        };
        let app_mgr = Arc::new(ApplicationManager::new_with_tls(cache_tls)?);

        Ok(Self {
            ctx: ctx.clone(),
            executors: new_ptr(HashMap::new()),
            client,
            app_mgr,
            dev_mgr,
        })
    }

    /// A manager with the given configuration and devices, and nothing to connect to.
    #[cfg(test)]
    pub(crate) fn for_test(ctx: FlameClusterContext, dev_mgr: Arc<DeviceManagers>) -> Self {
        Self {
            ctx,
            executors: new_ptr(HashMap::new()),
            client: BackendClient::default(),
            app_mgr: Arc::new(ApplicationManager::new().unwrap()),
            dev_mgr,
        }
    }

    pub async fn run(&mut self) -> Result<(), FlameError> {
        let (executor_tx, mut executor_rx) = mpsc::channel(32);

        let mut handler = StreamHandler::new(self.clone())?;
        let stream_handle = tokio::spawn(async move {
            handler.run(executor_tx).await;
        });

        tracing::info!(
            "Starting executor manager in streaming mode with shims <{:?}>",
            self.ctx.cluster.executors.shims
        );

        while let Some(ExecutorMessage::Update(executor)) = executor_rx.recv().await {
            if let Err(error) = self.handle_executor_update(executor).await {
                stream_handle.abort();
                let _ = stream_handle.await;
                return Err(error);
            }
        }

        let _ = stream_handle.await;

        Ok(())
    }

    async fn handle_executor_update(&mut self, mut executor: Executor) -> Result<(), FlameError> {
        let executor_id = executor.id.clone();
        let state = executor.state;

        let existing = lock_ptr!(self.executors)?.get(&executor_id).cloned();
        if state == ExecutorState::Released {
            // Session Manager only releases an executor after its own Releasing
            // unregistered it, and Releasing already freed the devices.
            lock_ptr!(self.executors)?.remove(&executor_id);
            return Ok(());
        }
        if existing.is_some() {
            tracing::debug!("Executor <{}> already exists", executor_id);
            return Ok(());
        }
        executor.app_mgr = Some(self.app_mgr.clone());
        executor.dev_mgr = Some(self.dev_mgr.clone());
        executor.context = Some(self.ctx.clone());
        // The session manager gives an executor the shim of its application. Keep it when
        // this manager runs that shim; otherwise use the default one, whose executor the
        // application is then not matched with.
        let executors = &self.ctx.cluster.executors;
        let shim = executors.shim_for(executor.shim);
        if shim != executor.shim {
            tracing::warn!(
                "Executor <{}> asks for the {:?} shim, which this executor manager does not run (it runs {:?}); using {:?}",
                executor.id,
                executor.shim,
                executors.shims,
                shim
            );
            executor.shim = shim;
        }
        executor.assignments = self.dev_mgr.allocate(&executor)?;
        let pointer = new_ptr(executor);
        lock_ptr!(self.executors)?.insert(executor_id, pointer.clone());
        executor::start(self.client.clone(), pointer)?;

        Ok(())
    }
}

pub async fn run(ctx: &FlameClusterContext) -> Result<(), FlameError> {
    #[cfg(target_os = "linux")]
    recover(ctx).await?;
    let mut manager = ExecutorManager::new(ctx).await?;
    manager.run().await?;

    Ok(())
}

/// Finish stale journal cleanup before opening the worker's backend connection
/// or advertising capacity. Runtime teardown stays behind the shim interface.
#[cfg(any(test, target_os = "linux"))]
async fn recover(ctx: &FlameClusterContext) -> Result<(), FlameError> {
    use common::apis::Shim;
    use std::collections::HashSet;
    use strum::IntoEnumIterator;

    for shim in Shim::iter() {
        let root = crate::volumes::executor_root(shim);
        if !root.try_exists()? {
            continue;
        }
        let volumes =
            crate::volumes::VolumeManager::prepare(&root, &ctx.cluster.executors.volumes).await?;
        volumes
            .cleanup(|id| async move { shims::destroy_instance(&id, shim).await })
            .await?;
    }
    // Volume-free services have no publication journals. Their stale groups
    // can still be retired best effort after the strict journal cleanup.
    if let Err(error) = crate::cgroup::CgroupRoot::system()
        .cleanup(&HashSet::new())
        .await
    {
        tracing::warn!(%error, "Failed to clean up stale executor cgroups");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::gpu::GpuManager;
    use common::apis::{ResourceRequirement, Shim};

    fn manager(workdir: &std::path::Path) -> ExecutorManager {
        ExecutorManager {
            ctx: FlameClusterContext::default(),
            executors: new_ptr(HashMap::new()),
            client: BackendClient::default(),
            app_mgr: Arc::new(ApplicationManager::new().unwrap()),
            dev_mgr: Arc::new(DeviceManagers::with_gpu(
                GpuManager::new()
                    .with_workdir(workdir)
                    .with_inventory(vec!["GPU-a".to_string()])
                    .unwrap(),
            )),
        }
    }

    fn executor(id: &str, state: ExecutorState) -> Executor {
        Executor {
            id: id.to_string(),
            application: "test-app".to_string(),
            resreq: ResourceRequirement {
                gpu: 1,
                ..Default::default()
            },
            assignments: Default::default(),
            node: "test-node".to_string(),
            shim: Shim::Host,
            session: None,
            task: None,
            context: None,
            app_mgr: None,
            dev_mgr: None,
            shim_instance: None,
            volume_mounts: Vec::new(),
            volume_manager: None,
            state,
        }
    }

    #[tokio::test]
    async fn local_release_does_not_free_fem_owned_devices() {
        let workdir = tempfile::tempdir().unwrap();
        let manager = manager(workdir.path());
        let mut exec = executor("executor-1", ExecutorState::Idle);
        exec.app_mgr = Some(manager.app_mgr.clone());
        exec.assignments = manager.dev_mgr.allocate(&exec).unwrap();
        let retained = exec.clone();
        assert!(Arc::ptr_eq(
            exec.app_mgr.as_ref().unwrap(),
            retained.app_mgr.as_ref().unwrap()
        ));
        exec.release().unwrap();
        let replacement = executor("executor-2", ExecutorState::Idle);
        assert!(manager.dev_mgr.allocate(&replacement).is_err());
        assert!(workdir.path().join("gpu/executor-1.json").exists());
        manager.dev_mgr.release(&exec).unwrap();
        manager.dev_mgr.allocate(&replacement).unwrap();
        manager.dev_mgr.release(&retained).unwrap();
        assert!(workdir.path().join("gpu/executor-2.json").exists());
    }

    #[tokio::test]
    async fn repeated_stream_update_preserves_assignment() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let mut existing = executor("executor-1", ExecutorState::Idle);
        existing.app_mgr = Some(manager.app_mgr.clone());
        existing.assignments = manager.dev_mgr.allocate(&existing).unwrap();
        let pointer = new_ptr(existing);
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".to_string(), pointer.clone());
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Idle))
            .await
            .unwrap();
        assert_eq!(
            lock_ptr!(pointer)
                .unwrap()
                .assignments
                .get(crate::devices::GPU)
                .unwrap()
                .devices(),
            ["GPU-a"]
        );
        assert!(manager
            .dev_mgr
            .allocate(&crate::devices::test_executor(
                (ResourceRequirement {
                    gpu: 1,
                    ..Default::default()
                })
                .clone()
            ))
            .is_err());
    }

    #[tokio::test]
    async fn exhausted_start_returns_error_without_inserting_executor() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let retained = crate::devices::test_executor(ResourceRequirement {
            gpu: 1,
            ..Default::default()
        });
        manager.dev_mgr.allocate(&retained).unwrap();
        let error = manager
            .handle_executor_update(executor("executor-1", ExecutorState::Void))
            .await
            .unwrap_err();
        assert!(matches!(error, FlameError::InvalidState(_)));
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Released))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        manager.dev_mgr.release(&retained).unwrap();
        assert!(manager
            .dev_mgr
            .allocate(&crate::devices::test_executor(
                (ResourceRequirement {
                    gpu: 1,
                    ..Default::default()
                })
                .clone()
            ))
            .is_ok());
    }

    #[tokio::test]
    async fn start_allocates_before_worker_runs_and_shares_application_manager() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Void))
            .await
            .unwrap();
        let pointer = lock_ptr!(manager.executors).unwrap()["executor-1"].clone();
        let exec = lock_ptr!(pointer).unwrap();
        assert_eq!(exec.assignments[crate::devices::GPU].devices(), ["GPU-a"]);
        assert!(Arc::ptr_eq(
            exec.app_mgr.as_ref().unwrap(),
            &manager.app_mgr
        ));
        assert!(manager
            .dev_mgr
            .allocate(&executor("executor-2", ExecutorState::Idle))
            .is_err());
    }

    #[tokio::test]
    async fn released_notification_removes_a_releasing_executor() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let mut existing = executor("executor-1", ExecutorState::Releasing);
        existing.assignments = manager.dev_mgr.allocate(&existing).unwrap();
        // Releasing frees the devices before it unregisters the executor.
        manager.dev_mgr.release(&existing).unwrap();
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), new_ptr(existing));
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Released))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        manager
            .dev_mgr
            .allocate(&executor("executor-2", ExecutorState::Idle))
            .unwrap();
    }

    #[tokio::test]
    async fn release_completion_removes_executor_and_ignores_duplicates() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let mut completed = executor("executor-1", ExecutorState::Released);
        completed.assignments = manager.dev_mgr.allocate(&completed).unwrap();
        // Releasing frees the devices before the executor is Released.
        manager.dev_mgr.release(&completed).unwrap();
        completed.release().unwrap();
        let pointer = new_ptr(completed);
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), pointer);
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Released))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
        let replacement = executor("executor-2", ExecutorState::Idle);
        manager.dev_mgr.allocate(&replacement).unwrap();
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Released))
            .await
            .unwrap();
        assert!(workdir.path().join("gpu/executor-2.json").exists());
    }

    #[tokio::test]
    async fn unknown_released_update_does_not_allocate_or_release_devices() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let original = executor("executor-1", ExecutorState::Idle);
        manager.dev_mgr.allocate(&original).unwrap();
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Released))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        assert!(workdir.path().join("gpu/executor-1.json").exists());
        manager.dev_mgr.release(&original).unwrap();
    }

    #[tokio::test]
    async fn replayed_releasing_executor_reuses_assignment_when_capacity_is_reserved() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let original = executor("executor-1", ExecutorState::Idle);
        let assignments = manager.dev_mgr.allocate(&original).unwrap();
        assert!(manager
            .dev_mgr
            .allocate(&executor("executor-2", ExecutorState::Idle))
            .is_err());
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Releasing))
            .await
            .unwrap();
        let existing = lock_ptr!(manager.executors)
            .unwrap()
            .get("executor-1")
            .unwrap()
            .clone();
        assert_eq!(lock_ptr!(existing).unwrap().assignments, assignments);
    }
}
