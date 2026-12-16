/*
Copyright 2025 The Flame Authors.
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

use crate::apis::{
    ApplicationAttributes, ExecutorState, Node, NodeInfo, NodeState, ResourceRequirement,
    SessionAttributes, Shim, TaskOptions,
};
use crate::ctx::{FlameCluster, FlameClusterContext, FlameExecutors, FlameLimits};
use crate::FlameError;
use bytes::Bytes;
use chrono::Utc;
use std::collections::HashSet;
use stdng::lock_ptr;

use crate::apis::Executor;
use crate::storage::engine::connect;

fn create_test_context(db_url: &str) -> FlameClusterContext {
    FlameClusterContext {
        cluster: FlameCluster {
            volumes: Default::default(),
            name: "test".to_string(),
            endpoint: "http://localhost:8080".to_string(),
            advertise: None,
            storage: db_url.to_string(),
            resreq: None,
            policies: vec!["priority".to_string(), "drf".to_string()],
            schedule_interval: 1000,
            executors: FlameExecutors::default(),
            tls: None,
            limits: FlameLimits {
                max_sessions: None,
                node: crate::ctx::FlameNodeLimits { max_executors: 10 },
                ..Default::default()
            },
            recovery: Default::default(),
            history: Default::default(),
            pprof: None,
        },
        cache: None,
    }
}

#[test]
fn test_load_data_resets_binding_executor_to_idle() -> Result<(), FlameError> {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", dir.path().display());

    let engine = tokio_test::block_on(connect(&url))?;

    let node = Node {
        name: "recovery-node".to_string(),
        state: NodeState::Ready,
        capacity: ResourceRequirement {
            cpu: 8,
            memory: 16384,
            gpu: 0,
        },
        allocatable: ResourceRequirement {
            cpu: 8,
            memory: 16384,
            gpu: 0,
        },
        info: NodeInfo::default(),
        shims: Vec::new(),
        creation_time: Default::default(),
    };
    tokio_test::block_on(engine.create_node(&node))?;
    tokio_test::block_on(engine.create_session(SessionAttributes {
        id: "incomplete-session".into(),
        application: "volatile-app".into(),
        ..Default::default()
    }))?;

    let stale_timestamp = Utc::now() - chrono::Duration::minutes(10);
    let binding_executor = Executor {
        version: 1,
        volumes: Default::default(),
        id: "binding-exec".to_string(),
        node: "recovery-node".to_string(),
        resreq: ResourceRequirement {
            cpu: 2,
            memory: 4096,
            gpu: 0,
        },
        shim: Shim::Host,
        application: "volatile-app".to_string(),
        task_id: None,
        ssn_id: Some("incomplete-session".to_string()),
        signal: None,
        attributes: HashSet::from([Bytes::from_static(b"volatile-key")]),
        creation_time: Utc::now(),
        latest_updated_timestamp: stale_timestamp,
        state: ExecutorState::Binding,
    };
    tokio_test::block_on(engine.create_executor(&binding_executor))?;

    let idle_executor = Executor {
        version: 1,
        volumes: Default::default(),
        id: "idle-exec".to_string(),
        node: "recovery-node".to_string(),
        resreq: ResourceRequirement {
            cpu: 2,
            memory: 4096,
            gpu: 0,
        },
        shim: Shim::Host,
        application: "volatile-app".to_string(),
        task_id: None,
        ssn_id: None,
        signal: None,
        attributes: HashSet::from([Bytes::from_static(b"volatile-key")]),
        creation_time: Utc::now(),
        latest_updated_timestamp: stale_timestamp,
        state: ExecutorState::Idle,
    };
    tokio_test::block_on(engine.create_executor(&idle_executor))?;

    let ctx = create_test_context(&url);
    let storage = tokio_test::block_on(crate::storage::new_ptr(&ctx))?;
    tokio_test::block_on(storage.load_data())?;

    let executors = tokio_test::block_on(storage.list_executors(None))?;
    assert_eq!(executors.len(), 2);

    let binding_exec = executors.iter().find(|e| e.id == "binding-exec").unwrap();
    assert_eq!(binding_exec.state, ExecutorState::Idle);
    assert_eq!(binding_exec.ssn_id, None);
    assert_eq!(binding_exec.application, "volatile-app");
    assert!(binding_exec.attributes.is_empty());
    assert!(binding_exec.latest_updated_timestamp > stale_timestamp);

    let idle_exec = executors.iter().find(|e| e.id == "idle-exec").unwrap();
    assert_eq!(idle_exec.state, ExecutorState::Idle);
    assert_eq!(idle_exec.application, "volatile-app");
    assert!(idle_exec.attributes.is_empty());
    assert!(idle_exec.latest_updated_timestamp > stale_timestamp);

    let persisted = tokio_test::block_on(connect(&url))?;
    let db_executor = tokio_test::block_on(persisted.get_executor(&"binding-exec".to_string()))?;
    assert!(db_executor.is_some());
    let db_executor = db_executor.unwrap();
    assert_eq!(db_executor.state, ExecutorState::Idle);
    assert_eq!(db_executor.ssn_id, None);
    assert_eq!(db_executor.application, "volatile-app");

    Ok(())
}

#[test]
fn test_load_data_preserves_other_executor_states() -> Result<(), FlameError> {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", dir.path().display());

    let engine = tokio_test::block_on(connect(&url))?;

    let node = Node {
        name: "state-node".to_string(),
        state: NodeState::Ready,
        capacity: ResourceRequirement {
            cpu: 8,
            memory: 16384,
            gpu: 0,
        },
        allocatable: ResourceRequirement {
            cpu: 8,
            memory: 16384,
            gpu: 0,
        },
        info: NodeInfo::default(),
        shims: Vec::new(),
        creation_time: Default::default(),
    };
    tokio_test::block_on(engine.create_node(&node))?;

    let states_to_test = vec![
        ("void-exec", ExecutorState::Void),
        ("idle-exec", ExecutorState::Idle),
        ("bound-exec", ExecutorState::Bound),
        ("unbinding-exec", ExecutorState::Unbinding),
        ("releasing-exec", ExecutorState::Releasing),
    ];

    for (id, state) in &states_to_test {
        let executor = Executor {
            version: 1,
            volumes: Default::default(),
            id: id.to_string(),
            node: "state-node".to_string(),
            resreq: ResourceRequirement {
                cpu: 1,
                memory: 1024,
                gpu: 0,
            },
            shim: Shim::Host,
            application: "state-app".to_string(),
            task_id: None,
            ssn_id: None,
            signal: None,
            attributes: Default::default(),
            creation_time: Utc::now(),
            latest_updated_timestamp: Utc::now(),
            state: *state,
        };
        tokio_test::block_on(engine.create_executor(&executor))?;
    }

    let ctx = create_test_context(&url);
    let storage = tokio_test::block_on(crate::storage::new_ptr(&ctx))?;
    tokio_test::block_on(storage.load_data())?;

    let executors = tokio_test::block_on(storage.list_executors(None))?;
    assert_eq!(executors.len(), states_to_test.len());

    for (id, expected_state) in &states_to_test {
        let exec = executors.iter().find(|e| e.id == *id).unwrap();
        assert_eq!(
            exec.state, *expected_state,
            "Executor {} should remain in {:?} state",
            id, expected_state
        );
        assert_eq!(exec.application, "state-app");
    }

    Ok(())
}

#[tokio::test]
async fn load_data_restores_pending_task_affinity() -> Result<(), FlameError> {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", dir.path().display());
    let ctx = create_test_context(&url);
    let shared = bytes::Bytes::from_static(b"shared");
    {
        let storage = crate::storage::new_ptr(&ctx).await?;
        storage
            .register_application("affinity-app".to_string(), ApplicationAttributes::default())
            .await?;
        storage
            .create_session(SessionAttributes {
                id: "affinity-session".to_string(),
                application: "affinity-app".to_string(),
                ..Default::default()
            })
            .await?;
        for _ in 0..2 {
            storage
                .create_task(
                    "affinity-session".to_string(),
                    None,
                    Some(TaskOptions {
                        affinity: [shared.clone()].into_iter().collect(),
                    }),
                )
                .await?;
        }
    }

    let recovered = crate::storage::new_ptr(&ctx).await?;
    recovered.load_data().await?;
    let session = recovered
        .get_session_ptr("affinity-session".to_string())
        .await?;
    let session = lock_ptr!(session)?;
    let pending = session
        .tasks_index
        .get(&crate::apis::TaskState::Pending)
        .expect("recovered session must contain Pending tasks");
    assert_eq!(pending.len(), 2);
    for task in pending.values() {
        assert!(lock_ptr!(task)?.affinity.contains(&shared));
    }
    Ok(())
}

#[tokio::test]
async fn orphan_binding_preserves_ownership_and_blocks_reuse_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("fs://{}", dir.path().display());
    let engine = connect(&url).await.unwrap();
    let node = Node {
        name: "orphan-node".into(),
        state: NodeState::Ready,
        ..Default::default()
    };
    engine.create_node(&node).await.unwrap();
    engine
        .create_executor(&Executor {
            id: "orphan-executor".into(),
            node: node.name.clone(),
            application: "app".into(),
            ssn_id: Some("lost-session".into()),
            state: ExecutorState::Binding,
            ..Default::default()
        })
        .await
        .unwrap();
    let storage = crate::storage::new_ptr(&create_test_context(&url))
        .await
        .unwrap();
    storage.load_data().await.unwrap();
    let executor = storage
        .list_executors(None)
        .await
        .unwrap()
        .items
        .pop()
        .unwrap();
    assert_eq!(executor.ssn_id.as_deref(), Some("lost-session"));
    assert_eq!(executor.state, ExecutorState::Binding);
    assert_eq!(
        storage.get_node(&node.name).unwrap().unwrap().state,
        NodeState::NotReady
    );
    let spec = SessionAttributes {
        id: "lost-session".into(),
        application: "app".into(),
        ..Default::default()
    };
    assert!(matches!(
        storage.create_session(spec.clone()).await,
        Err(FlameError::InvalidState(_))
    ));
    assert!(matches!(
        storage
            .open_session(spec.id.clone(), Some(spec.clone()))
            .await,
        Err(FlameError::InvalidState(_))
    ));
    assert!(matches!(
        storage.open_session(spec.id.clone(), None).await,
        Err(FlameError::NotFound(_))
    ));
    storage.delete_executor(executor.id).await.unwrap();
    storage.create_session(spec).await.unwrap();
}
