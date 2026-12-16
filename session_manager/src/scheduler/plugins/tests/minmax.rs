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

use std::sync::Arc;

use super::super::minmax::*;
use super::super::{compute_demand, Plugin, PluginsOptions};
use crate::model::{
    AppInfo, ExecutorInfo, ExecutorInfoPtr, NodeInfo, SessionInfo, SessionInfoPtr, SnapShot,
    ALL_EXECUTOR,
};
use common::apis::{ExecutorState, ResourceRequirement, SessionState, TaskState};
use common::ctx::FlameLimits;

fn plugin(snapshot: &SnapShot) -> MinMaxPlugin {
    let mut plugin = MinMaxPlugin::default();
    plugin.setup(snapshot).unwrap();
    plugin
}

fn limited_session(max_instances: Option<u32>) -> SessionInfoPtr {
    Arc::new(SessionInfo {
        id: "session".to_string(),
        application: "app".to_string(),
        max_instances,
        tasks_status: [(TaskState::Pending, 10)].into_iter().collect(),
        ..Default::default()
    })
}

fn executor(id: &str, node: &str, state: ExecutorState) -> ExecutorInfoPtr {
    Arc::new(ExecutorInfo {
        id: id.to_string(),
        node: node.to_string(),
        state,
        ..Default::default()
    })
}

#[test]
fn gang_is_the_batch_size_while_tasks_are_pending_or_it_is_kept_warm() {
    let snapshot = SnapShot::new();
    let mut plugin = plugin(&snapshot);
    let gang = |min_instances, batch_size, pending| {
        Arc::new(SessionInfo {
            min_instances,
            batch_size,
            tasks_status: [(TaskState::Pending, pending)].into_iter().collect(),
            ..limited_session(None).as_ref().clone()
        })
    };

    // A minimum is a floor of long-lived instances, not a gang: one executor satisfies it.
    let minimum = gang(3, 1, 1);
    plugin.on_session_bind(executor("a", "node", ExecutorState::Bound), minimum.clone());
    assert_eq!(plugin.is_satisfied(&minimum), Some(true));

    // A gang needs every member while tasks wait ...
    let batch = gang(0, 3, 1);
    assert_eq!(plugin.is_satisfied(&batch), Some(false));
    plugin.on_session_bind(executor("b", "node", ExecutorState::Bound), batch.clone());
    assert_eq!(plugin.is_satisfied(&batch), Some(false));
    plugin.on_session_bind(executor("c", "node", ExecutorState::Bound), batch.clone());
    assert_eq!(plugin.is_satisfied(&batch), Some(true));

    // ... and demands them while tasks wait or it is kept warm (a gang's `min_instances` is its
    // size), and nothing otherwise.
    assert_eq!(compute_demand(&gang(0, 4, 1)), 4);
    assert_eq!(compute_demand(&gang(0, 4, 0)), 0);
    assert_eq!(compute_demand(&gang(4, 4, 0)), 4);
    assert_eq!(compute_demand(&gang(0, 1, 3)), 3);
    assert_eq!(compute_demand(&gang(3, 1, 0)), 3);
}

#[test]
fn gang_kept_warm_is_formed_all_at_once_before_its_first_task() {
    let snapshot = SnapShot::new();
    let mut plugin = plugin(&snapshot);
    let warm = Arc::new(SessionInfo {
        min_instances: 3,
        batch_size: 3,
        ..limited_session(None).as_ref().clone()
    });
    assert_eq!(plugin.is_satisfied(&warm), Some(false));
    plugin.on_session_bind(executor("a", "node", ExecutorState::Bound), warm.clone());
    assert_eq!(plugin.is_satisfied(&warm), Some(false));
    plugin.on_session_bind(executor("b", "node", ExecutorState::Bound), warm.clone());
    plugin.on_session_bind(executor("c", "node", ExecutorState::Bound), warm.clone());
    assert_eq!(plugin.is_satisfied(&warm), Some(true));
    // Shuffle only reclaims bindings above demand, and a gang kept warm demands its whole
    // size with no task pending, so none of its executors is reclaimed.
    assert_eq!(plugin.is_overused(&warm), None);
}

#[test]
fn only_open_sessions_demand_executors() {
    let snapshot = SnapShot::new();
    let mut plugin = plugin(&snapshot);
    let open = Arc::new(SessionInfo {
        min_instances: 1,
        ..limited_session(None).as_ref().clone()
    });
    assert_eq!(compute_demand(&open), 10);
    assert_eq!(plugin.is_underused(&open), Some(true));

    for state in [
        SessionState::Closed,
        SessionState::Suspending,
        SessionState::Suspended,
    ] {
        let ssn = Arc::new(SessionInfo {
            state,
            ..open.as_ref().clone()
        });
        assert_eq!(compute_demand(&ssn), 0, "{state}");
        assert_eq!(plugin.is_underused(&ssn), None, "{state}");
        plugin.on_session_bind(executor("one", "node", ExecutorState::Bound), ssn.clone());
        assert_eq!(plugin.is_overused(&ssn), Some(true), "{state}");
        plugin.on_session_unbind(executor("one", "node", ExecutorState::Bound), ssn);
    }
}

#[test]
fn overused_preserves_demand_and_applies_effective_maximum() {
    let snapshot = SnapShot::new();
    let mut plugin = plugin(&snapshot);
    let session = Arc::new(SessionInfo {
        min_instances: 1,
        tasks_status: Default::default(),
        ..limited_session(None).as_ref().clone()
    });
    for id in ["one", "two", "three"] {
        plugin.on_session_bind(executor(id, "node", ExecutorState::Bound), session.clone());
    }
    assert_eq!(plugin.is_overused(&session), Some(true));
    for task_state in [TaskState::Pending, TaskState::Running] {
        let busy = Arc::new(SessionInfo {
            tasks_status: [(task_state, 3)].into_iter().collect(),
            ..session.as_ref().clone()
        });
        assert_eq!(plugin.is_overused(&busy), None);
        let bounded = Arc::new(SessionInfo {
            max_instances: Some(2),
            ..busy.as_ref().clone()
        });
        assert_eq!(plugin.is_overused(&bounded), Some(true));
    }
    plugin.on_session_unbind(
        executor("one", "node", ExecutorState::Bound),
        session.clone(),
    );
    plugin.on_session_unbind(
        executor("two", "node", ExecutorState::Bound),
        session.clone(),
    );
    assert_eq!(plugin.is_overused(&session), None);
    plugin.limits.session.max_executors = Some(0);
    assert_eq!(plugin.is_overused(&session), Some(true));
}

#[test]
fn overused_excludes_departures_across_scheduling_cycles() {
    let snapshot = SnapShot::new();
    let session = Arc::new(SessionInfo {
        min_instances: 1,
        tasks_status: Default::default(),
        ..limited_session(None).as_ref().clone()
    });
    for (id, state) in [
        ("binding", ExecutorState::Binding),
        ("bound", ExecutorState::Bound),
        ("departing", ExecutorState::Unbinding),
    ] {
        snapshot
            .add_executor(Arc::new(ExecutorInfo {
                signal: (id == "departing").then_some(common::apis::Signal::Interrupt),
                ssn_id: Some(session.id.clone()),
                application: session.application.clone(),
                ..executor(id, "node", state).as_ref().clone()
            }))
            .unwrap();
    }
    let mut plugin = plugin(&snapshot);
    assert_eq!(plugin.is_overused(&session), Some(true));
    let bound = snapshot.find_executors(ALL_EXECUTOR).unwrap()["bound"].clone();
    plugin.on_executor_interrupt(bound.clone(), session.clone());
    assert_eq!(plugin.is_overused(&session), None);
    snapshot
        .update_executor(Arc::new(ExecutorInfo {
            signal: Some(common::apis::Signal::Interrupt),
            ..bound.as_ref().clone()
        }))
        .unwrap();
    plugin.setup(&snapshot).unwrap();
    assert_eq!(plugin.is_overused(&session), None);
    assert_eq!(plugin.node_executors["node"], 3);
    assert_eq!(plugin.application_executors["app"], 3);
    assert_eq!(plugin.session_executors[&session.id], 3);
    assert_eq!(plugin.session_interrupted[&session.id], 2);
}

#[test]
fn interrupted_reservations_preserve_capacity_and_session_ceiling() {
    use crate::scheduler::plugins::{PluginManager, PluginsOptions};
    for request in [
        ResourceRequirement {
            cpu: 1,
            ..Default::default()
        },
        ResourceRequirement {
            memory: 1024,
            ..Default::default()
        },
        ResourceRequirement {
            gpu: 1,
            ..Default::default()
        },
    ] {
        let snapshot = SnapShot::new();
        let session = Arc::new(SessionInfo {
            resreq: Some(request.clone()),
            ..limited_session(Some(1)).as_ref().clone()
        });
        snapshot.add_session(session.clone()).unwrap();
        let node = Arc::new(NodeInfo {
            os: "linux".into(),
            volume_drivers: Default::default(),
            name: "node".into(),
            allocatable: request.clone(),
            state: common::apis::NodeState::Ready,
            shims: vec![common::apis::Shim::Host],
        });
        snapshot.add_node(node.clone()).unwrap();
        let retained = Arc::new(ExecutorInfo {
            ssn_id: Some(session.id.clone()),
            application: session.application.clone(),
            resreq: request,
            ..executor("retained", "node", ExecutorState::Bound)
                .as_ref()
                .clone()
        });
        snapshot.add_executor(retained.clone()).unwrap();
        let mut policy = plugin(&snapshot);
        policy.on_executor_interrupt(retained.clone(), session.clone());
        assert_eq!(policy.session_executors[&session.id], 1);
        assert_eq!(policy.is_overused(&session), None);
        assert_eq!(policy.is_ready(&session), Some(true));
        assert_eq!(policy.is_underused(&session), Some(false));
        assert_eq!(policy.is_allocatable(&node, &session), Some(false));
        snapshot
            .update_executor(Arc::new(ExecutorInfo {
                signal: Some(common::apis::Signal::Interrupt),
                ..retained.as_ref().clone()
            }))
            .unwrap();
        policy.setup(&snapshot).unwrap();
        assert_eq!(policy.session_executors[&session.id], 1);
        assert_eq!(policy.is_allocatable(&node, &session), Some(false));
        assert_eq!(policy.is_ready(&session), Some(true));
        let manager = PluginManager::setup(
            &snapshot,
            &PluginsOptions {
                policies: vec!["drf".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let interrupted = snapshot.find_executors(ALL_EXECUTOR).unwrap()[&retained.id].clone();
        assert!(!manager.is_available(&interrupted, &session).unwrap());
        assert!(!manager.is_reclaimable(&interrupted).unwrap());
        assert!(!manager.is_allocatable(&node, &session).unwrap());
        assert!(!manager.is_overused(&session).unwrap());
        assert_eq!(policy.node_executors["node"], 1);
        assert_eq!(policy.application_executors["app"], 1);
    }
}

#[test]
fn resource_capacity_counts_retained_and_inflight_executors() {
    for request in [
        ResourceRequirement {
            cpu: 1,
            ..Default::default()
        },
        ResourceRequirement {
            memory: 1024,
            ..Default::default()
        },
        ResourceRequirement {
            gpu: 1,
            ..Default::default()
        },
    ] {
        for state in [
            ExecutorState::Void,
            ExecutorState::Binding,
            ExecutorState::Idle,
            ExecutorState::Bound,
            ExecutorState::Unbinding,
            ExecutorState::Releasing,
        ] {
            let snapshot = SnapShot::new();
            let retained = Arc::new(ExecutorInfo {
                resreq: request.clone(),
                ..executor("retained", "node", state).as_ref().clone()
            });
            snapshot.add_executor(retained.clone()).unwrap();
            let node = Arc::new(NodeInfo {
                os: "linux".into(),
                volume_drivers: Default::default(),
                name: "node".into(),
                allocatable: ResourceRequirement {
                    cpu: request.cpu * 2,
                    memory: request.memory * 2,
                    gpu: request.gpu * 2,
                },
                ..Default::default()
            });
            let session = Arc::new(SessionInfo {
                resreq: Some(request.clone()),
                ..limited_session(None).as_ref().clone()
            });
            let mut plugin = plugin(&snapshot);
            plugin.limits.node.max_executors = 10;
            assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
            // Reserving retained capacity does not charge resources twice.
            plugin.on_executor_pipeline(retained, session.clone());
            assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
            let new = Arc::new(ExecutorInfo {
                resreq: request.clone(),
                ..executor("new", "node", ExecutorState::Void)
                    .as_ref()
                    .clone()
            });
            plugin.on_executor_create(new, session.clone());
            assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
            // Only Released executors stop consuming capacity at next setup.
            let released = Arc::new(ExecutorInfo {
                state: ExecutorState::Released,
                resreq: request.clone(),
                ..executor("retained", "node", state).as_ref().clone()
            });
            snapshot
                .update_executor_state(released, ExecutorState::Released)
                .unwrap();
            plugin.setup(&snapshot).unwrap();
            assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
        }
    }
}

#[test]
fn session_limit_defers_below_cap_and_blocks_zero() {
    let snapshot = SnapShot::new();
    let plugin = plugin(&snapshot);
    assert_eq!(plugin.is_ready(&limited_session(None)), None);
    assert_eq!(plugin.is_ready(&limited_session(Some(1))), None);
    assert_eq!(plugin.is_ready(&limited_session(Some(0))), Some(true));
}

#[test]
fn task_demand_counts_running_binding_and_pipeline_reservations() {
    let mut plugin = plugin(&SnapShot::new());
    let session = Arc::new(SessionInfo {
        tasks_status: [(TaskState::Pending, 1), (TaskState::Running, 2)]
            .into_iter()
            .collect(),
        ..limited_session(None).as_ref().clone()
    });
    for index in 0..3 {
        assert_eq!(plugin.is_ready(&session), None);
        let reserved = executor(&format!("executor-{index}"), "node", ExecutorState::Binding);
        plugin.on_executor_create(reserved.clone(), session.clone());
        let binding = Arc::new(ExecutorInfo {
            ssn_id: Some(session.id.clone()),
            ..reserved.as_ref().clone()
        });
        plugin.on_session_bind(binding, session.clone());
        assert_eq!(plugin.session_executors[&session.id], index + 1);
    }
    assert_eq!(plugin.is_ready(&session), Some(true));
}

#[test]
fn minimum_counts_pipeline_bindings_and_defers_when_satisfied() {
    let mut plugin = plugin(&SnapShot::new());
    let session = Arc::new(SessionInfo {
        min_instances: 2,
        tasks_status: Default::default(),
        ..limited_session(None).as_ref().clone()
    });
    assert_eq!(plugin.is_underused(&session), Some(true));
    assert_eq!(plugin.is_ready(&session), Some(false));
    let first = executor("first", "node", ExecutorState::Void);
    plugin.on_executor_create(first, session.clone());
    assert_eq!(plugin.is_ready(&session), Some(false));
    plugin.on_session_bind(
        executor("second", "node", ExecutorState::Binding),
        session.clone(),
    );
    assert_eq!(plugin.is_underused(&session), None);
    assert_eq!(plugin.is_ready(&session), Some(true));
    plugin.on_session_unbind(
        executor("second", "node", ExecutorState::Bound),
        session.clone(),
    );
    assert_eq!(plugin.is_underused(&session), Some(true));
    assert_eq!(plugin.is_ready(&session), Some(false));
}

#[test]
fn underused_while_below_task_demand() {
    let mut plugin = plugin(&SnapShot::new());
    let session = Arc::new(SessionInfo {
        tasks_status: [(TaskState::Pending, 2)].into_iter().collect(),
        ..limited_session(None).as_ref().clone()
    });
    assert_eq!(plugin.is_underused(&session), Some(true));
    for index in 0..2 {
        plugin.on_session_bind(
            executor(&format!("executor-{index}"), "node", ExecutorState::Binding),
            session.clone(),
        );
    }
    assert_eq!(plugin.is_underused(&session), None);
}

#[test]
fn session_ceiling_takes_precedence_over_minimum() {
    let session = Arc::new(SessionInfo {
        min_instances: 3,
        ..limited_session(Some(1)).as_ref().clone()
    });
    let mut plugin = plugin(&SnapShot::new());
    plugin.on_executor_pipeline(
        executor("first", "node", ExecutorState::Void),
        session.clone(),
    );
    assert_eq!(plugin.is_ready(&session), Some(true));
    assert_eq!(plugin.is_underused(&session), Some(false));
    plugin.limits.session.max_executors = Some(0);
    assert_eq!(plugin.is_ready(&session), Some(true));
    assert_eq!(plugin.is_underused(&session), Some(false));
}

#[tokio::test]
async fn warmup_without_pending_tasks_works_with_each_demand_policy() {
    use crate::scheduler::actions::{AllocateAction, DispatchAction};
    use crate::scheduler::Context;
    use common::apis::{
        ApplicationAttributes, Node, NodeState, ResourceRequirement, SessionAttributes,
    };
    use common::ctx::{FlameCluster, FlameClusterContext};

    for policies in [
        vec!["drf", "das"],
        vec!["priority", "drf", "das"],
        vec!["priority", "das"],
    ] {
        for cluster_ceiling in [None, Some(2)] {
            let directory = tempfile::tempdir().unwrap();
            let config = FlameClusterContext {
                cluster: FlameCluster {
                    storage: format!("fs://{}", directory.path().display()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let storage = crate::storage::new_ptr(&config).await.unwrap();
            let controller = crate::controller::new_ptr(storage);
            controller
                .register_application("app".into(), ApplicationAttributes::default())
                .await
                .unwrap();
            let capacity = ResourceRequirement {
                cpu: 16,
                memory: 16384,
                gpu: 0,
            };
            controller
                .storage()
                .register_node(&Node {
                    name: "node".into(),
                    capacity: capacity.clone(),
                    allocatable: capacity,
                    state: NodeState::Ready,
                    shims: vec![common::apis::Shim::Host],
                    ..Default::default()
                })
                .await
                .unwrap();
            let session = controller
                .create_session(SessionAttributes {
                    recoverable: true,
                    id: "warmup".into(),
                    application: "app".into(),
                    min_instances: 3,
                    resreq: Some(ResourceRequirement {
                        cpu: 1,
                        memory: 1024,
                        gpu: 0,
                    }),
                    ..Default::default()
                })
                .await
                .unwrap();
            let mut options = PluginsOptions {
                policies: policies.iter().map(|policy| policy.to_string()).collect(),
                ..Default::default()
            };
            options.limits.session.max_executors = cluster_ceiling;
            let expected = cluster_ceiling.unwrap_or(3) as usize;
            for cycle in 0..8 {
                let mut context = Context::new(controller.clone(), &options).await.unwrap();
                DispatchAction::new_ptr()
                    .execute(&mut context)
                    .await
                    .unwrap();
                AllocateAction::new_ptr()
                    .execute(&mut context)
                    .await
                    .unwrap();
                let executors = controller.list_executors(None).await.unwrap();
                assert!(
                    executors.len() <= expected,
                    "cycle {cycle}, policies {policies:?}"
                );
                for executor in executors {
                    if executor.state == ExecutorState::Void {
                        controller.register_executor(&executor).await.unwrap();
                    }
                }
            }
            let executors = controller.list_executors(None).await.unwrap();
            assert_eq!(executors.len(), expected, "policies {policies:?}");
            assert!(executors
                .iter()
                .all(|executor| executor.state == ExecutorState::Binding
                    && executor.ssn_id.as_ref() == Some(&session.id)));
            assert!(controller
                .get_session(session.id.clone())
                .await
                .unwrap()
                .tasks
                .is_empty());
        }
    }
}

#[test]
fn cluster_session_ceiling_preserves_tighter_entity_limits() {
    for (entity_limit, effective_limit) in [(None, 2), (Some(10), 2), (Some(1), 1)] {
        let mut plugin = plugin(&SnapShot::new());
        plugin.limits.session.max_executors = Some(2);
        let session = limited_session(entity_limit);
        for index in 0..effective_limit {
            assert_eq!(plugin.is_ready(&session), None);
            plugin.on_session_bind(
                executor(&format!("executor-{index}"), "node", ExecutorState::Idle),
                session.clone(),
            );
        }
        assert_eq!(plugin.is_ready(&session), Some(true));
    }
    let mut plugin = plugin(&SnapShot::new());
    plugin.limits.session.max_executors = Some(0);
    assert_eq!(plugin.is_ready(&limited_session(None)), Some(true));
}

#[test]
fn cluster_application_ceiling_preserves_tighter_entity_limits() {
    for (entity_limit, effective_limit) in [(None, 2), (Some(10), 2), (Some(1), 1)] {
        let snapshot = SnapShot::new();
        if let Some(max_instances) = entity_limit {
            snapshot
                .add_application(Arc::new(AppInfo {
                    name: "app".to_string(),
                    max_instances,
                    ..Default::default()
                }))
                .unwrap();
        }
        let mut plugin = plugin(&snapshot);
        plugin.limits.application.max_executors = Some(2);
        let session = limited_session(None);
        let node = Arc::new(NodeInfo::default());
        for index in 0..effective_limit {
            assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
            plugin.on_executor_create(
                Arc::new(ExecutorInfo {
                    id: format!("executor-{index}"),
                    application: "app".to_string(),
                    state: ExecutorState::Void,
                    ..Default::default()
                }),
                session.clone(),
            );
        }
        assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
    }
    let mut plugin = plugin(&SnapShot::new());
    plugin.limits.application.max_executors = Some(0);
    assert_eq!(
        plugin.is_allocatable(&Arc::new(NodeInfo::default()), &limited_session(None)),
        Some(false)
    );
}

#[test]
fn session_limit_counts_live_owners_from_setup() {
    for state in [
        ExecutorState::Binding,
        ExecutorState::Bound,
        ExecutorState::Released,
    ] {
        let snapshot = SnapShot::new();
        let session = limited_session(Some(1));
        snapshot
            .add_executor(Arc::new(ExecutorInfo {
                id: "owned".to_string(),
                state,
                ssn_id: Some(session.id.clone()),
                ..Default::default()
            }))
            .unwrap();
        snapshot
            .add_executor(Arc::new(ExecutorInfo {
                id: "other-session".to_string(),
                state: ExecutorState::Bound,
                ssn_id: Some("other".to_string()),
                ..Default::default()
            }))
            .unwrap();
        let plugin = plugin(&snapshot);
        assert_eq!(
            plugin.is_ready(&session),
            (state != ExecutorState::Released).then_some(true)
        );
    }
}

#[test]
fn binding_callbacks_update_session_limit() {
    let snapshot = SnapShot::new();
    let idle = executor("bound", "node", ExecutorState::Idle);
    snapshot.add_executor(idle.clone()).unwrap();
    let mut plugin = plugin(&snapshot);
    let session = limited_session(Some(1));
    assert_eq!(plugin.is_ready(&session), None);
    plugin.on_session_bind(idle.clone(), session.clone());
    assert_eq!(plugin.is_ready(&session), Some(true));
    assert_eq!(plugin.session_executors[&session.id], 1);
    assert_eq!(
        plugin
            .session_interrupted
            .get(&session.id)
            .copied()
            .unwrap_or(0),
        0
    );
    let bound = Arc::new(ExecutorInfo {
        state: ExecutorState::Bound,
        ssn_id: Some(session.id.clone()),
        ..idle.as_ref().clone()
    });
    plugin.on_session_unbind(bound, session.clone());
    assert_eq!(plugin.is_ready(&session), None);
    assert_eq!(plugin.session_executors[&session.id], 0);
    assert_eq!(
        plugin
            .session_interrupted
            .get(&session.id)
            .copied()
            .unwrap_or(0),
        0
    );
}

#[test]
fn pipeline_callbacks_count_reserved_executors_as_active() {
    let mut plugin = plugin(&SnapShot::new());
    let session = limited_session(Some(2));
    let first = executor("first", "node", ExecutorState::Void);
    plugin.on_executor_create(first, session.clone());
    assert_eq!(plugin.is_ready(&session), None);
    plugin.on_executor_pipeline(
        executor("second", "node", ExecutorState::Unbinding),
        session.clone(),
    );
    assert_eq!(plugin.is_ready(&session), Some(true));
}

#[test]
fn application_limit_counts_startup_retention_and_release_across_sessions() {
    let session = limited_session(None);
    let node = Arc::new(NodeInfo {
        os: "linux".into(),
        volume_drivers: Default::default(),
        name: "new-node".to_string(),
        ..Default::default()
    });
    for state in [
        ExecutorState::Void,
        ExecutorState::Binding,
        ExecutorState::Bound,
        ExecutorState::Idle,
        ExecutorState::Releasing,
        ExecutorState::Released,
    ] {
        let snapshot = SnapShot::new();
        snapshot
            .add_application(Arc::new(AppInfo {
                name: "app".to_string(),
                max_instances: 1,
                ..Default::default()
            }))
            .unwrap();
        let executor = Arc::new(ExecutorInfo {
            id: "retained".to_string(),
            node: "other-node".to_string(),
            application: "app".to_string(),
            ssn_id: Some("other-session".to_string()),
            state,
            ..Default::default()
        });
        snapshot.add_executor(executor.clone()).unwrap();
        let plugin = plugin(&snapshot);
        assert_eq!(
            plugin.is_allocatable(&node, &session),
            Some(state == ExecutorState::Released)
        );
        // The cap prohibits creation; retained executor reuse remains
        // governed by compatibility and the session's own limit.
        assert_eq!(plugin.is_available(&executor, &session), None);
    }
}

#[test]
fn zero_application_limit_blocks_creation_without_blocking_reuse() {
    let snapshot = SnapShot::new();
    snapshot
        .add_application(Arc::new(AppInfo {
            name: "app".to_string(),
            max_instances: 0,
            ..Default::default()
        }))
        .unwrap();
    let plugin = plugin(&snapshot);
    let session = limited_session(None);
    let node = Arc::new(NodeInfo::default());
    assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
    assert_eq!(plugin.is_ready(&session), None);
    assert_eq!(
        plugin.is_available(&executor("idle", "node", ExecutorState::Idle), &session),
        None
    );
}

#[test]
fn pipeline_callbacks_count_application_instances_once_and_binding_reuses_them() {
    let snapshot = SnapShot::new();
    snapshot
        .add_application(Arc::new(AppInfo {
            name: "app".to_string(),
            max_instances: 2,
            ..Default::default()
        }))
        .unwrap();
    let retained = Arc::new(ExecutorInfo {
        id: "retained".to_string(),
        application: "app".to_string(),
        state: ExecutorState::Idle,
        ..Default::default()
    });
    snapshot.add_executor(retained.clone()).unwrap();
    let mut plugin = plugin(&snapshot);
    let session = limited_session(Some(2));
    let node = Arc::new(NodeInfo::default());
    assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
    plugin.on_session_bind(retained.clone(), session.clone());
    assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
    plugin.on_session_unbind(
        Arc::new(ExecutorInfo {
            state: ExecutorState::Bound,
            ssn_id: Some(session.id.clone()),
            ..retained.as_ref().clone()
        }),
        session.clone(),
    );
    let new = Arc::new(ExecutorInfo {
        id: "new".to_string(),
        application: "app".to_string(),
        state: ExecutorState::Void,
        ..Default::default()
    });
    plugin.on_executor_create(new, session.clone());
    assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
    assert_eq!(plugin.is_ready(&session), None);
    // Pipelining an existing instance changes its reservation, not the
    // number of application processes occupying capacity.
    plugin.on_executor_pipeline(retained, session.clone());
    assert_eq!(plugin.application_executors["app"], 2);
    assert_eq!(plugin.is_ready(&session), Some(true));
}

#[test]
fn enforces_each_nodes_limit_and_ignores_released_records() {
    let snapshot = SnapShot::new();
    snapshot
        .add_executor(executor("active-a", "node-a", ExecutorState::Idle))
        .unwrap();
    snapshot
        .add_executor(executor("released-a", "node-a", ExecutorState::Released))
        .unwrap();

    let mut plugin = MinMaxPlugin {
        limits: FlameLimits {
            node: common::ctx::FlameNodeLimits { max_executors: 1 },
            ..Default::default()
        },
        ..Default::default()
    };
    plugin.setup(&snapshot).unwrap();

    let session = Arc::new(SessionInfo::default());
    let node_a = Arc::new(NodeInfo {
        os: "linux".into(),
        volume_drivers: Default::default(),
        name: "node-a".to_string(),
        ..Default::default()
    });
    let node_b = Arc::new(NodeInfo {
        os: "linux".into(),
        volume_drivers: Default::default(),
        name: "node-b".to_string(),
        ..Default::default()
    });

    assert_eq!(plugin.is_allocatable(&node_a, &session), Some(false));
    assert_eq!(plugin.is_allocatable(&node_b, &session), Some(true));
}

#[test]
fn creation_and_pipeline_charge_distinct_capacity_and_session_reservations() {
    let snapshot = SnapShot::new();
    let retained = executor("retained", "other-node", ExecutorState::Void);
    snapshot.add_executor(retained.clone()).unwrap();
    let mut plugin = MinMaxPlugin {
        limits: FlameLimits {
            node: common::ctx::FlameNodeLimits { max_executors: 1 },
            ..Default::default()
        },
        ..Default::default()
    };
    plugin.setup(&snapshot).unwrap();

    let session = Arc::new(SessionInfo::default());
    let node = Arc::new(NodeInfo {
        os: "linux".into(),
        volume_drivers: Default::default(),
        name: "node".to_string(),
        ..Default::default()
    });
    let created = executor("new", "node", ExecutorState::Void);

    assert_eq!(plugin.is_allocatable(&node, &session), Some(true));
    plugin.on_executor_create(created, session.clone());
    assert_eq!(plugin.node_executors["node"], 1);
    assert_eq!(plugin.session_executors[&session.id], 1);
    plugin.on_executor_pipeline(retained, session.clone());
    assert_eq!(plugin.node_executors["other-node"], 1);
    assert_eq!(plugin.node_executors["node"], 1);
    assert_eq!(plugin.session_executors[&session.id], 2);
    assert_eq!(plugin.is_allocatable(&node, &session), Some(false));
}
