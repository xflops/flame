/*
Copyright 2023 The Flame Authors.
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
use common::apis::{
    ExecutorState, SessionAttributes, Volume, VolumeAttributes, VolumeMount, VolumeState,
};

#[tokio::test]
async fn persisted_pending_volume_delays_allocation_and_nonready_volume_delays_binding(
) -> Result<(), FlameError> {
    for shim in [Shim::Host, Shim::Cri] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = FlameClusterContext::default();
        config.cluster.storage = format!("fs://{}", directory.path().display());
        let storage = storage::new_ptr(&config).await?;
        let controller = controller::new_ptr(storage.clone());
        let mut application = new_test_application();
        application.shim = shim;
        application.image = (shim == Shim::Cri).then(|| "test/runtime:latest".into());
        controller
            .register_application("flmtest".into(), application)
            .await?;
        let mut node = new_test_node("node".into());
        node.info.os = "linux".into();
        node.shims = vec![shim];
        node.info
            .volume_drivers
            .insert("nfs".into(), "nfs.csi.k8s.io".into());
        storage.register_node(&node).await?;
        let volume = storage
            .create_volume(&Volume::new(VolumeAttributes {
                name: "data".into(),
                driver: "nfs".into(),
                parameters: HashMap::new(),
                capacity_bytes: None,
                read_only: false,
            }))
            .await?;
        let session = controller
            .create_session(SessionAttributes {
                id: Uuid::new_v4().to_string(),
                application: "flmtest".into(),
                volumes: HashMap::from([(
                    "data".into(),
                    VolumeMount {
                        mount_path: "/data".into(),
                        read_only: false,
                    },
                )]),
                resreq: Some(ResourceRequirement {
                    cpu: 1,
                    memory: 1024,
                    gpu: 0,
                }),
                ..Default::default()
            })
            .await?;
        controller
            .create_task(session.id.clone(), None, None)
            .await?;
        let options = PluginsOptions {
            policies: vec!["priority".into()],
            ..Default::default()
        };
        let mut pending = Context::new(controller.clone(), &options).await?;
        assert_eq!(pending.snapshot.get_volume("data")?.unwrap().id, volume.id);
        assert!(pending
            .snapshot
            .get_session(&session.id)?
            .volumes
            .contains_key("data"));
        AllocateAction::new_ptr().execute(&mut pending).await?;
        assert!(controller.list_executors(None).await?.is_empty());

        let mut ready = volume;
        ready.driver_name = Some("nfs.csi.k8s.io".into());
        ready.volume_handle = Some("backend-handle".into());
        ready.state = VolumeState::Ready;
        let ready = storage.update_volume(&ready).await?;
        // Existing scheduling caches remain immutable; the next cycle reads Storage.
        assert_eq!(
            pending.snapshot.get_volume("data")?.unwrap().state,
            VolumeState::Provisioning
        );
        let mut allocatable = Context::new(controller.clone(), &options).await?;
        AllocateAction::new_ptr().execute(&mut allocatable).await?;
        let executors = controller.list_executors(None).await?;
        assert_eq!(executors.len(), 1);
        assert_eq!(executors[0].shim, shim);
        controller.register_executor(&executors[0]).await?;

        // Binding must reject unsupported runtimes even if it bypasses the
        // scheduler's snapshot filters.
        let executor_ptr = storage.get_executor_ptr(executors[0].id.clone())?;
        {
            stdng::lock_ptr!(executor_ptr)?.shim = Shim::Wasm;
        }
        assert!(controller
            .bind_session(executors[0].id.clone(), session.id.clone())
            .await
            .is_err());
        {
            stdng::lock_ptr!(executor_ptr)?.shim = shim;
        }
        node.info.os = "darwin".into();
        storage.register_node(&node).await?;
        assert!(controller
            .bind_session(executors[0].id.clone(), session.id.clone())
            .await
            .is_err());
        node.info.os = "linux".into();
        storage.register_node(&node).await?;

        let mut failed = ready;
        failed.state = VolumeState::Failed;
        let failed = storage.update_volume(&failed).await?;
        let mut blocked = Context::new(controller.clone(), &options).await?;
        DispatchAction::new_ptr().execute(&mut blocked).await?;
        let executors = controller.list_executors(None).await?;
        assert_eq!(executors[0].state, ExecutorState::Idle);
        assert_eq!(executors[0].ssn_id, None);

        let mut ready = failed;
        ready.state = VolumeState::Ready;
        storage.update_volume(&ready).await?;
        let mut bindable = Context::new(controller.clone(), &options).await?;
        DispatchAction::new_ptr().execute(&mut bindable).await?;
        let executors = controller.list_executors(None).await?;
        assert_eq!(executors[0].state, ExecutorState::Binding);
        assert_eq!(executors[0].ssn_id.as_deref(), Some(session.id.as_str()));
        assert_eq!(executors[0].volumes, session.volumes);
        let resolved = controller
            .resolved_executor_volumes(&executors[0].id, &session)
            .await?;
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, ready.id);
        // Closing the session alone cannot make a mounted resource deletable.
        controller.close_session(session.id.clone()).await?;
        assert!(storage
            .update_volume_state(&resolved[0], VolumeState::Deleting)
            .await
            .is_err());
        controller.unbind_executor(executors[0].id.clone()).await?;
        assert_eq!(
            controller.list_executors(None).await?[0].volumes,
            session.volumes
        );
        controller
            .unbind_executor_completed(
                executors[0].id.clone(),
                if shim == Shim::Cri {
                    session.volumes.clone()
                } else {
                    Default::default()
                },
            )
            .await?;
        if shim == Shim::Cri {
            assert_eq!(
                controller.list_executors(None).await?[0].volumes,
                session.volumes
            );
            assert!(storage
                .update_volume_state(&resolved[0], VolumeState::Deleting)
                .await
                .is_err());
            let different = controller
                .create_session(SessionAttributes {
                    id: Uuid::new_v4().to_string(),
                    application: "flmtest".into(),
                    resreq: session.resreq.clone(),
                    ..Default::default()
                })
                .await?;
            assert!(controller
                .bind_session(executors[0].id.clone(), different.id.clone())
                .await
                .is_err());
            controller.close_session(different.id).await?;
            let same = controller
                .create_session(SessionAttributes {
                    id: Uuid::new_v4().to_string(),
                    application: "flmtest".into(),
                    resreq: session.resreq.clone(),
                    volumes: session.volumes.clone(),
                    ..Default::default()
                })
                .await?;
            controller
                .bind_session(executors[0].id.clone(), same.id.clone())
                .await?;
            controller.unbind_executor(executors[0].id.clone()).await?;
            controller
                .unbind_executor_completed(executors[0].id.clone(), same.volumes.clone())
                .await?;
            controller.close_session(same.id).await?;
            controller.release_executor(executors[0].id.clone()).await?;
            assert!(storage
                .update_volume_state(&resolved[0], VolumeState::Deleting)
                .await
                .is_err());
            controller
                .unregister_executor(executors[0].id.clone())
                .await?;
        } else {
            assert!(controller.list_executors(None).await?[0].volumes.is_empty());
        }
        storage
            .update_volume_state(&resolved[0], VolumeState::Deleting)
            .await?;
    }
    Ok(())
}
