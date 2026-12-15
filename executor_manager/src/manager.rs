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

use common::apis::ExecutorState;
use common::{ctx::FlameClusterContext, FlameError};
use stdng::{lock_ptr, new_ptr, MutexPtr};

use crate::appmgr::ApplicationManager;
use crate::client::BackendClient;
use crate::devices::DeviceManagers;
use crate::executor::{self, Executor, ExecutorHandle, ExecutorPtr, ExecutorSignal};
use crate::shims;
use crate::stream_handler::StreamHandler;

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
        let mut handler = StreamHandler::new(self.clone())?;
        tracing::info!(
            "Starting executor manager in streaming mode with shims <{:?}>",
            self.ctx.cluster.executors.shims
        );
        let stream = handler.run();
        tokio::pin!(stream);
        let mut reap_interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            tokio::select! {
                result = &mut stream => return result,
                _ = reap_interval.tick() => self.reap_interrupted()?,
            }
        }
    }

    /// Remove interrupted executors after their local release completes.
    pub(crate) fn reap_interrupted(&self) -> Result<(), FlameError> {
        lock_ptr!(self.executors)?.retain(|_, executor| {
            let executor = executor.lock();
            !(executor.signal == Some(ExecutorSignal::Interrupted)
                && executor.state == ExecutorState::Released)
        });
        Ok(())
    }

    pub(crate) async fn handle_executor_update(
        &mut self,
        mut executor: Executor,
    ) -> Result<(), FlameError> {
        let executor_id = executor.id.clone();
        let state = executor.state;
        let version = executor.version;

        let existing = lock_ptr!(self.executors)?.get(&executor_id).cloned();
        if existing.is_none() && version > 0 {
            tracing::debug!(executor_id = %executor_id, version, "Ignoring update for unknown executor");
            return Ok(());
        }
        if let Some(existing) = existing.as_ref() {
            if version == 0 {
                existing.interrupt_executor();
                return Ok(());
            }
            let mut current = lock_ptr!(existing)?;
            if version <= current.version {
                tracing::debug!(executor_id = %executor_id, version,
                    current_version = current.version, "Ignoring stale executor update");
                return Ok(());
            }
            current.version = version;
            if state == ExecutorState::Released {
                if current.signal == Some(ExecutorSignal::Interrupted) {
                    return Ok(());
                }
            } else {
                if state == ExecutorState::Releasing {
                    tracing::debug!(executor_id = %executor_id, "Ignoring releasing executor update");
                } else {
                    tracing::debug!(executor_id = %executor_id, "Executor already exists");
                }
                return Ok(());
            }
        }
        if state == ExecutorState::Released {
            lock_ptr!(self.executors)?.remove(&executor_id);
            return Ok(());
        }
        self.prepare_executor(&mut executor);
        executor.assignments = self.dev_mgr.allocate(&executor)?;
        let pointer = new_ptr(executor);
        lock_ptr!(self.executors)?.insert(executor_id, pointer.clone());
        executor::start(self.client.clone(), pointer)?;

        Ok(())
    }

    fn prepare_executor(&self, executor: &mut Executor) {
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
    }

    /// Ask all local executors to interrupt after an inventory mismatch.
    pub(crate) fn interrupt_executors(&self) -> Result<(), FlameError> {
        for executor in lock_ptr!(self.executors)?.values() {
            executor.interrupt_executor();
        }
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
        let root = executor::executor_root(shim);
        if !root.try_exists()? {
            continue;
        }
        let volumes =
            common::volumes::VolumeManager::prepare(&root, &ctx.cluster.executors.volumes).await?;
        volumes
            .cleanup(|id| async move { shims::destroy_instance(&id, shim).await })
            .await?;
    }
    // Volume-free services have no publication journals. Retire their stale
    // groups before registering the node with an empty executor inventory.
    crate::cgroup::CgroupRoot::system()
        .cleanup(&HashSet::new())
        .await?;
    let executors = &ctx.cluster.executors;
    DeviceManagers::cleanup(
        &executors.devices,
        std::path::Path::new("."),
        |id| async move { shims::reclaim_device(&id, &executors.shims).await },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::gpu::GpuManager;
    use async_trait::async_trait;
    use common::apis::{ResourceRequirement, Shim};

    struct ForceShim {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
        allow: Arc<AtomicBool>,
    }

    #[async_trait]
    impl crate::shims::Shim for ForceShim {
        async fn create_instance(&mut self, _: Arc<ApplicationManager>) -> Result<(), FlameError> {
            unreachable!()
        }
        async fn on_session_enter(
            &mut self,
            _: &common::apis::SessionContext,
        ) -> Result<crate::shims::SessionEnterResponse, FlameError> {
            unreachable!()
        }
        async fn on_task_invoke(
            &mut self,
            _: &common::apis::TaskContext,
        ) -> Result<crate::shims::TaskInvokeResponse, FlameError> {
            unreachable!()
        }
        async fn on_session_leave(&mut self) -> Result<(), FlameError> {
            unreachable!()
        }
        async fn destroy_instance(&mut self) -> Result<(), FlameError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if !self.allow.load(Ordering::SeqCst) {
                return Err(FlameError::Internal("cleanup blocked".into()));
            }
            Ok(())
        }
    }

    struct CleanupShim(std::sync::Arc<std::sync::atomic::AtomicUsize>, bool);

    #[async_trait::async_trait]
    impl crate::shims::Shim for CleanupShim {
        async fn create_instance(&mut self, _: Arc<ApplicationManager>) -> Result<(), FlameError> {
            unreachable!()
        }
        async fn on_session_enter(
            &mut self,
            _: &common::apis::SessionContext,
        ) -> Result<crate::shims::SessionEnterResponse, FlameError> {
            unreachable!()
        }
        async fn on_task_invoke(
            &mut self,
            _: &common::apis::TaskContext,
        ) -> Result<crate::shims::TaskInvokeResponse, FlameError> {
            unreachable!()
        }
        async fn on_session_leave(&mut self) -> Result<(), FlameError> {
            unreachable!()
        }
        async fn destroy_instance(&mut self) -> Result<(), FlameError> {
            panic!("forceful cleanup must not invoke graceful teardown")
        }
        async fn interrupt_instance(&mut self) -> Result<(), FlameError> {
            let attempt = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.1 && attempt == 0 {
                return Err(FlameError::Internal("temporary cleanup failure".into()));
            }
            Ok(())
        }
    }

    use std::sync::atomic::{AtomicBool, Ordering};

    struct ControlledCleanup {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
        allow: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::shims::Shim for ControlledCleanup {
        async fn create_instance(&mut self, _: Arc<ApplicationManager>) -> Result<(), FlameError> {
            unreachable!()
        }
        async fn on_session_enter(
            &mut self,
            _: &common::apis::SessionContext,
        ) -> Result<crate::shims::SessionEnterResponse, FlameError> {
            unreachable!()
        }
        async fn on_task_invoke(
            &mut self,
            _: &common::apis::TaskContext,
        ) -> Result<crate::shims::TaskInvokeResponse, FlameError> {
            unreachable!()
        }
        async fn on_session_leave(&mut self) -> Result<(), FlameError> {
            unreachable!()
        }
        async fn destroy_instance(&mut self) -> Result<(), FlameError> {
            unreachable!()
        }
        async fn interrupt_instance(&mut self) -> Result<(), FlameError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.allow.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(FlameError::Internal("cleanup blocked".into()))
            }
        }
    }

    #[tokio::test]
    async fn mismatch_waits_for_real_manager_cleanup_to_succeed() {
        let mut manager = ExecutorManager::for_test(
            FlameClusterContext::default(),
            Arc::new(DeviceManagers::default()),
        );
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let allow = Arc::new(AtomicBool::new(false));
        let mut stale = executor("executor-1", ExecutorState::Bound);
        stale.resreq = ResourceRequirement::default();
        stale.dev_mgr = Some(manager.dev_mgr.clone());
        stale.shim_instance = Some(stdng::async_ptr(ControlledCleanup {
            attempts: attempts.clone(),
            allow: allow.clone(),
        }));
        let stale = new_ptr(stale);
        executor::start(manager.client.clone(), stale.clone()).unwrap();
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), stale);

        let handler = StreamHandler::new(manager.clone()).unwrap();
        let gate = tokio::spawn(async move { handler.interrupt_executors().await });

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while attempts.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!gate.is_finished(), "a failed cleanup must block reconnect");
        allow.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(6), gate)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(attempts.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn mismatch_cleans_up_an_update_processed_by_the_old_stream() {
        let mut manager = ExecutorManager::for_test(
            FlameClusterContext::default(),
            Arc::new(DeviceManagers::default()),
        );
        manager.ctx.cluster.executors.shims = vec![Shim::Wasm];
        let mut stale = executor("old-stream-executor", ExecutorState::Void);
        stale.shim = Shim::Wasm;
        stale.resreq = ResourceRequirement::default();
        manager.handle_executor_update(stale).await.unwrap();
        let handler = StreamHandler::new(manager.clone()).unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(6),
            handler.interrupt_executors(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
    }

    #[tokio::test]
    async fn inventory_cleanup_retries_without_removing_executor_or_freeing_devices_early() {
        let workdir = tempfile::tempdir().unwrap();
        let manager = manager(workdir.path());
        let mut stale = executor("executor-1", ExecutorState::Bound);
        stale.assignments = manager.dev_mgr.allocate(&stale).unwrap();
        stale.dev_mgr = Some(manager.dev_mgr.clone());
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        stale.shim_instance = Some(stdng::async_ptr(CleanupShim(attempts.clone(), true)));
        let stale_ptr = new_ptr(stale);
        executor::start(manager.client.clone(), stale_ptr.clone()).unwrap();
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), stale_ptr);
        let other_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut other = executor("executor-2", ExecutorState::Bound);
        other.resreq = ResourceRequirement::default();
        other.dev_mgr = Some(manager.dev_mgr.clone());
        other.shim_instance = Some(stdng::async_ptr(CleanupShim(other_attempts.clone(), false)));
        let other_ptr = new_ptr(other);
        executor::start(manager.client.clone(), other_ptr.clone()).unwrap();
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-2".into(), other_ptr);
        manager.interrupt_executors().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while attempts.load(std::sync::atomic::Ordering::SeqCst) == 0
                || other_attempts.load(std::sync::atomic::Ordering::SeqCst) == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        manager.reap_interrupted().unwrap();
        assert!(lock_ptr!(manager.executors)
            .unwrap()
            .contains_key("executor-1"));
        assert!(workdir.path().join("gpu/executor-1.json").exists());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while attempts.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            while lock_ptr!(manager.executors).unwrap()["executor-1"]
                .lock()
                .state
                != ExecutorState::Released
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        manager.reap_interrupted().unwrap();
        assert!(!lock_ptr!(manager.executors)
            .unwrap()
            .contains_key("executor-1"));
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(other_attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn released_update_keeps_interrupted_executor_until_local_cleanup_finishes() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let pointer = new_ptr(executor("executor-1", ExecutorState::Bound));
        pointer.interrupt_executor();
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), pointer.clone());
        manager
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 1))
            .await
            .unwrap();
        manager.reap_interrupted().unwrap();
        assert!(lock_ptr!(manager.executors)
            .unwrap()
            .contains_key("executor-1"));

        lock_ptr!(pointer).unwrap().state = ExecutorState::Released;
        manager.reap_interrupted().unwrap();
        let remaining = lock_ptr!(manager.executors).unwrap();
        assert!(!remaining.contains_key("executor-1"));
    }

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
            version: 0,
            signal: None,
            state,
        }
    }

    fn versioned_executor(id: &str, state: ExecutorState, version: u64) -> Executor {
        let mut executor = executor(id, state);
        executor.version = version;
        executor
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
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Idle, 1))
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
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 1))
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
        assert!(exec.signal.is_none());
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
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 1))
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
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 1))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
        let replacement = executor("executor-2", ExecutorState::Idle);
        manager.dev_mgr.allocate(&replacement).unwrap();
        manager
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 1))
            .await
            .unwrap();
        assert!(workdir.path().join("gpu/executor-2.json").exists());
    }

    #[tokio::test]
    async fn delayed_update_does_not_recreate_reaped_executor() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let released = new_ptr(executor("executor-1", ExecutorState::Released));
        released.interrupt_executor();
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), released);
        manager.reap_interrupted().unwrap();
        manager
            .handle_executor_update(versioned_executor(
                "executor-1",
                ExecutorState::Releasing,
                1,
            ))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
        manager
            .dev_mgr
            .allocate(&executor("executor-2", ExecutorState::Idle))
            .unwrap();
    }

    #[tokio::test]
    async fn unknown_released_update_does_not_allocate_or_release_devices() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let original = executor("executor-1", ExecutorState::Idle);
        manager.dev_mgr.allocate(&original).unwrap();
        manager
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 1))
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

    #[tokio::test]
    async fn releasing_update_does_not_restart_existing_executor() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let existing = new_ptr(executor("executor-1", ExecutorState::Idle));
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), existing.clone());
        manager
            .handle_executor_update(versioned_executor(
                "executor-1",
                ExecutorState::Releasing,
                1,
            ))
            .await
            .unwrap();
        let current = lock_ptr!(manager.executors).unwrap()["executor-1"].clone();
        assert!(Arc::ptr_eq(&existing, &current));
        assert_eq!(current.lock().state, ExecutorState::Idle);
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
    }

    #[tokio::test]
    async fn nonzero_replays_do_not_recreate_released_executor() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        lock_ptr!(manager.executors).unwrap().insert(
            "executor-1".into(),
            new_ptr(executor("executor-1", ExecutorState::Released)),
        );
        manager
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 1))
            .await
            .unwrap();
        for state in [
            ExecutorState::Void,
            ExecutorState::Idle,
            ExecutorState::Releasing,
        ] {
            manager
                .handle_executor_update(versioned_executor("executor-1", state, 1))
                .await
                .unwrap();
        }
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
    }

    #[tokio::test]
    async fn only_newer_nonzero_updates_are_accepted() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let mut existing = executor("executor-1", ExecutorState::Idle);
        existing.version = 3;
        let existing = new_ptr(existing);
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), existing.clone());
        for version in [2, 3] {
            manager
                .handle_executor_update(versioned_executor(
                    "executor-1",
                    ExecutorState::Released,
                    version,
                ))
                .await
                .unwrap();
            assert!(lock_ptr!(manager.executors)
                .unwrap()
                .contains_key("executor-1"));
        }
        manager
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Idle, 4))
            .await
            .unwrap();
        assert_eq!(lock_ptr!(existing).unwrap().version, 4);
        manager
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 4))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors)
            .unwrap()
            .contains_key("executor-1"));
        manager
            .handle_executor_update(versioned_executor("executor-1", ExecutorState::Released, 5))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors).unwrap().is_empty());
    }

    #[tokio::test]
    async fn force_interrupt_waits_for_cleanup_and_retries_failure() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let attempts = Arc::new(AtomicUsize::new(0));
        let allow = Arc::new(AtomicBool::new(false));
        let mut old = executor("executor-1", ExecutorState::Bound);
        old.application = "old-app".into();
        old.version = 10;
        old.dev_mgr = Some(manager.dev_mgr.clone());
        old.assignments = manager.dev_mgr.allocate(&old).unwrap();
        old.shim_instance = Some(stdng::async_ptr(ForceShim {
            attempts: attempts.clone(),
            allow: allow.clone(),
        }));
        let pointer = new_ptr(old);
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), pointer.clone());
        executor::start(manager.client.clone(), pointer.clone()).unwrap();
        let mut force = executor("executor-1", ExecutorState::Void);
        force.application = "new-app".into();
        manager.handle_executor_update(force).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while attempts.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(lock_ptr!(pointer).unwrap().application, "old-app");
        assert!(workdir.path().join("gpu/executor-1.json").exists());
        allow.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while lock_ptr!(pointer).unwrap().state != ExecutorState::Released {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(attempts.load(Ordering::SeqCst) >= 2);
        assert_eq!(lock_ptr!(pointer).unwrap().version, 10);
        assert_eq!(lock_ptr!(pointer).unwrap().application, "old-app");
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
        manager.reap_interrupted().unwrap();
        assert!(!lock_ptr!(manager.executors)
            .unwrap()
            .contains_key("executor-1"));
    }

    #[tokio::test]
    async fn forced_release_cleans_before_removing_existing_executor() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        let attempts = Arc::new(AtomicUsize::new(0));
        let allow = Arc::new(AtomicBool::new(false));
        let mut old = executor("executor-1", ExecutorState::Bound);
        old.dev_mgr = Some(manager.dev_mgr.clone());
        old.assignments = manager.dev_mgr.allocate(&old).unwrap();
        old.shim_instance = Some(stdng::async_ptr(ForceShim {
            attempts: attempts.clone(),
            allow: allow.clone(),
        }));
        let pointer = new_ptr(old);
        lock_ptr!(manager.executors)
            .unwrap()
            .insert("executor-1".into(), pointer.clone());
        executor::start(manager.client.clone(), pointer.clone()).unwrap();
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Released))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while attempts.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        manager.reap_interrupted().unwrap();
        assert!(lock_ptr!(manager.executors)
            .unwrap()
            .contains_key("executor-1"));
        assert!(workdir.path().join("gpu/executor-1.json").exists());
        allow.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                manager.reap_interrupted().unwrap();
                if lock_ptr!(manager.executors).unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!workdir.path().join("gpu/executor-1.json").exists());
    }

    #[tokio::test]
    async fn zero_version_update_creates_executor() {
        let workdir = tempfile::tempdir().unwrap();
        let mut manager = manager(workdir.path());
        manager
            .handle_executor_update(executor("executor-1", ExecutorState::Idle))
            .await
            .unwrap();
        assert!(lock_ptr!(manager.executors)
            .unwrap()
            .contains_key("executor-1"));
    }
}
