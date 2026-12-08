/*
Copyright 2025 The xflops Authors.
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
use tempfile::TempDir;

async fn create_test_engine() -> (FilesystemEngine, TempDir) {
    let temp_dir = TempDir::new().unwrap();
    let url = format!("filesystem://{}", temp_dir.path().display());
    let _engine_ptr = FilesystemEngine::new_ptr(&url).unwrap();

    let engine = FilesystemEngine {
        base_path: temp_dir.path().to_path_buf(),
        record_size: task_record_size(),
        sessions: RwLock::new(HashMap::new()),
        applications: RwLock::new(HashMap::new()),
        nodes: RwLock::new(HashMap::new()),
        executors: RwLock::new(HashMap::new()),
        volumes: RwLock::new(HashMap::new()),
    };

    (engine, temp_dir)
}

#[tokio::test]
async fn history_and_recovery_reads_reject_corrupt_metadata() {
    let (engine, _dir) = create_test_engine().await;
    engine
        .register_application("corrupt".into(), ApplicationAttributes::default())
        .unwrap();
    engine
        .create_session(SessionAttributes {
            id: "corrupt".into(),
            application: "corrupt".into(),
            ..Default::default()
        })
        .unwrap();
    engine.create_task("corrupt".into(), None, None).unwrap();
    let path = engine.session_path("corrupt").join("tasks.bin");
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] ^= 0xff;
    fs::write(path, bytes).unwrap();
    assert!(engine
        .find_task_metadata(&TaskFilter::by_session("corrupt"))
        .is_err());
    assert!(engine
        .find_task_metadata(&TaskFilter::terminal("corrupt"))
        .is_err());
}

#[tokio::test]
async fn finished_reads_skip_active_payloads_and_release_task_gates() {
    let (engine, _dir) = create_test_engine().await;
    engine
        .register_application("scan".into(), ApplicationAttributes::default())
        .unwrap();
    engine
        .create_session(SessionAttributes {
            id: "scan".into(),
            application: "scan".into(),
            ..Default::default()
        })
        .unwrap();
    for _ in 0..16 {
        let task = engine.create_task("scan".into(), None, None).unwrap();
        engine
            .update_task_result(
                task.clone(),
                TaskResult {
                    state: TaskState::Succeed,
                    output: Some(Bytes::from("history")),
                    message: None,
                },
            )
            .unwrap();
    }
    engine
        .create_task("scan".into(), Some(Bytes::from("active input")), None)
        .unwrap();
    // Finished reads filter metadata before loading active task payloads.
    fs::write(engine.session_path("scan").join("inputs.bin"), []).unwrap();
    assert_eq!(
        engine
            .find_task_metadata(&TaskFilter::terminal("scan"))
            .unwrap()
            .len(),
        16
    );
    assert_eq!(
        engine
            .find_task_metadata(&TaskFilter::by_session("scan"))
            .unwrap()
            .len(),
        17
    );
    assert!(engine
        .get_task(TaskGID {
            ssn_id: "scan".into(),
            task_id: 17
        })
        .is_err());
    // Corrupt payloads fail detailed reads while metadata lists remain readable.
    fs::write(engine.session_path("scan").join("outputs.bin"), []).unwrap();
    assert_eq!(
        engine
            .find_task_metadata(&TaskFilter::terminal("scan"))
            .unwrap()
            .len(),
        16
    );
    assert!(engine
        .get_task(TaskGID {
            ssn_id: "scan".into(),
            task_id: 1
        })
        .is_err());
    assert_eq!(
        engine
            .find_task_metadata(&TaskFilter::by_session("scan"))
            .unwrap()
            .len(),
        17
    );
    assert!(engine
        .get_task(TaskGID {
            ssn_id: "scan".into(),
            task_id: 17
        })
        .is_err());
    // Closing counts metadata without loading corrupted task payloads.
    let closed = engine.close_session("scan".into()).unwrap();
    assert_eq!(closed.task_counts.succeed, 16);
    assert_eq!(closed.task_counts.cancelled, 1);
    let repeated = engine.close_session("scan".into()).unwrap();
    assert_eq!(repeated.task_counts, closed.task_counts);
    let shared = engine.session_entry("scan").unwrap();
    let entry = shared.read();
    assert!(entry.tasks.lock().is_empty());
    {
        let gate = entry.task_lock(1);
        entry.with_task_read(1, || ());
        assert!(Arc::ptr_eq(&gate, &entry.task_lock(1)));
    }
    entry.with_task_read(1, || ());
    assert!(entry.tasks.lock().is_empty());
}

#[tokio::test]
async fn test_record_size_is_constant() {
    let size1 = task_record_size();
    let size2 = task_record_size();
    assert_eq!(size1, size2);

    // Verify different metadata values produce same size
    let meta1 = TaskMetadata::default();
    let meta2 = TaskMetadata {
        id: u64::MAX,
        version: u32::MAX,
        checksum: u32::MAX,
        state: 255,
        creation_time: i64::MAX,
        completion_time: i64::MAX,
        input_offset: u64::MAX,
        input_len: u64::MAX,
        output_offset: u64::MAX,
        output_len: u64::MAX,
        affinity_offset: u64::MAX,
        affinity_len: u64::MAX,
    };

    let buf1 = postcard::to_allocvec(&meta1).unwrap();
    let buf2 = postcard::to_allocvec(&meta2).unwrap();

    assert_eq!(buf1.len(), buf2.len());
}

#[tokio::test]
async fn test_checksum_calculation() {
    let meta = TaskMetadata {
        id: 1,
        version: 1,
        checksum: 0,
        state: TaskState::Pending as u8,
        creation_time: 1234567890,
        completion_time: 0,
        input_offset: 0,
        input_len: 100,
        output_offset: 0,
        output_len: 0,
        affinity_offset: 0,
        affinity_len: 0,
    };

    let checksum1 = calculate_checksum(&meta);
    let checksum2 = calculate_checksum(&meta);

    assert_eq!(checksum1, checksum2);

    // Different metadata should produce different checksum
    let meta2 = TaskMetadata { id: 2, ..meta };

    let checksum3 = calculate_checksum(&meta2);
    assert_ne!(checksum1, checksum3);
}

#[tokio::test]
async fn test_url_parsing() {
    std::env::set_var("FLAME_HOME", "/opt/flame");

    let path1 = FilesystemEngine::parse_url("filesystem:///var/lib/flame").unwrap();
    assert_eq!(path1, PathBuf::from("/var/lib/flame"));

    let path2 = FilesystemEngine::parse_url("file:///tmp/flame").unwrap();
    assert_eq!(path2, PathBuf::from("/tmp/flame"));

    let path3 = FilesystemEngine::parse_url("fs:///data").unwrap();
    assert_eq!(path3, PathBuf::from("/data"));

    let path4 = FilesystemEngine::parse_url("fs://data").unwrap();
    assert_eq!(path4, PathBuf::from("/opt/flame/data"));

    let path5 = FilesystemEngine::parse_url("filesystem://data/sessions").unwrap();
    assert_eq!(path5, PathBuf::from("/opt/flame/data/sessions"));

    let path6 = FilesystemEngine::parse_url("file://storage").unwrap();
    assert_eq!(path6, PathBuf::from("/opt/flame/storage"));

    std::env::remove_var("FLAME_HOME");

    let err = FilesystemEngine::parse_url("sqlite:///tmp/flame.db");
    assert!(err.is_err());
}

#[tokio::test]
async fn test_application_lifecycle() {
    let (engine, _temp_dir) = create_test_engine().await;

    // Register application
    let attr = ApplicationAttributes {
        shim: Shim::Host,
        image: Some("test-image".to_string()),
        description: Some("Test application".to_string()),
        labels: vec!["test".to_string()],
        command: Some("/bin/test".to_string()),
        arguments: vec!["--arg1".to_string()],
        environments: std::collections::HashMap::new(),
        working_directory: Some("/tmp".to_string()),
        max_instances: 10,
        delay_release: Duration::seconds(60),
        schema: None,
        url: None,
        installer: None,
    };

    let app = engine
        .register_application("test-app".to_string(), attr.clone())
        .unwrap();
    assert_eq!(app.name, "test-app");
    assert_eq!(app.state, ApplicationState::Enabled);

    // Get application
    let app2 = engine.get_application("test-app".to_string()).unwrap();
    assert_eq!(app2.name, "test-app");

    // Find applications
    let apps = engine.find_applications(None).unwrap();
    assert_eq!(apps.len(), 1);

    // Update application
    let updated_attr = ApplicationAttributes {
        shim: Shim::Cri,
        image: Some("updated-image".to_string()),
        description: Some("Updated description".to_string()),
        ..attr
    };
    let app3 = engine
        .update_application("test-app".to_string(), updated_attr)
        .unwrap();
    assert_eq!(app3.description, Some("Updated description".to_string()));
    assert_eq!(app3.shim, Shim::Cri);
    assert_eq!(app3.image.as_deref(), Some("updated-image"));
    assert_eq!(app3.version, 2);

    let result = engine.delete_application("test-app".to_string());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));

    let disabled = engine
        .update_application_state("test-app".to_string(), ApplicationState::Disabled)
        .unwrap();
    assert_eq!(disabled.version, 3);
    let unchanged = engine
        .update_application_state("test-app".to_string(), ApplicationState::Disabled)
        .unwrap();
    assert_eq!(unchanged.version, disabled.version);

    let result = engine.update_application(
        "test-app".to_string(),
        ApplicationAttributes {
            image: Some("must-not-be-written".to_string()),
            ..Default::default()
        },
    );
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
    let unchanged = engine.get_application("test-app".to_string()).unwrap();
    assert_eq!(unchanged.version, disabled.version);
    assert_eq!(unchanged.image, disabled.image);

    let filter = ApplicationFilter::by_state(ApplicationState::Disabled);
    let disabled_apps = engine.find_applications(Some(&filter)).unwrap();
    assert_eq!(disabled_apps.len(), 1);
    assert_eq!(disabled_apps[0].name, "test-app");

    engine.delete_application("test-app".to_string()).unwrap();

    // Verify it's gone
    let result = engine.get_application("test-app".to_string());
    assert!(result.is_err());
}

#[tokio::test]
async fn test_application_deletion_waits_for_open_sessions() {
    let (engine, _temp_dir) = create_test_engine().await;
    engine
        .register_application("test-app".to_string(), ApplicationAttributes::default())
        .unwrap();
    engine
        .create_session(SessionAttributes {
            id: "test-session".to_string(),
            application: "test-app".to_string(),
            ..Default::default()
        })
        .unwrap();
    engine
        .update_application_state("test-app".to_string(), ApplicationState::Disabled)
        .unwrap();

    let open_sessions = SessionFilter::by_application_state("test-app", SessionState::Open);
    assert_eq!(
        engine
            ._list_sessions_metadata(Some(&open_sessions))
            .unwrap()
            .len(),
        1
    );
    let result = engine.delete_application("test-app".to_string());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));

    engine.close_session("test-session".to_string()).unwrap();
    let result = engine.delete_application("test-app".to_string());
    assert!(matches!(result, Err(FlameError::InvalidState(_))));
    assert!(engine.get_session("test-session".to_string()).is_ok());

    engine.delete_session("test-session".to_string()).unwrap();
    engine.delete_application("test-app".to_string()).unwrap();
    assert!(matches!(
        engine.get_session("test-session".to_string()),
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn test_application_deletion_fails_closed_on_unreadable_session() {
    let (engine, _temp_dir) = create_test_engine().await;
    engine
        .register_application("test-app".to_string(), ApplicationAttributes::default())
        .unwrap();
    engine
        .update_application_state("test-app".to_string(), ApplicationState::Disabled)
        .unwrap();
    fs::create_dir_all(engine.session_path("incomplete-session")).unwrap();

    let sessions = SessionFilter {
        application: Some("test-app".to_string()),
        ..SessionFilter::default()
    };
    assert!(engine._list_sessions_metadata(Some(&sessions)).is_err());
    assert!(engine.delete_application("test-app".to_string()).is_err());
    assert!(engine.get_application("test-app".to_string()).is_ok());
}

#[tokio::test]
async fn test_session_lifecycle() {
    let (engine, _temp_dir) = create_test_engine().await;

    // First register an application
    let app_attr = ApplicationAttributes {
        shim: Shim::Host,
        image: None,
        description: None,
        labels: vec![],
        command: Some("/bin/test".to_string()),
        arguments: vec![],
        environments: std::collections::HashMap::new(),
        working_directory: None,
        max_instances: 10,
        delay_release: Duration::seconds(0),
        schema: None,
        url: None,
        installer: None,
    };
    engine
        .register_application("test-app".to_string(), app_attr)
        .unwrap();

    // Create session
    let ssn_attr = SessionAttributes {
        volumes: Default::default(),
        batch_size: 1,
        tokens: [("service".into(), "credential".into())].into(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: Some(Bytes::from("test data")),
        min_instances: 0,
        max_instances: None,
        priority: 0,
        resreq: None,
    };

    let session = engine.create_session(ssn_attr).unwrap();
    assert_eq!(session.id, "test-session");
    assert_eq!(session.status.state, SessionState::Open);

    // Get session
    let session2 = engine.get_session("test-session".to_string()).unwrap();
    assert_eq!(session2.id, "test-session");
    assert_eq!(
        session2.tokens.get("service").map(String::as_str),
        Some("credential")
    );

    // Find sessions
    let sessions = engine.find_session_metadata().unwrap();
    assert_eq!(sessions.len(), 1);

    // Close session (should work since no tasks)
    let closed = engine.close_session("test-session".to_string()).unwrap();
    assert_eq!(closed.status.state, SessionState::Closed);

    // Delete session
    let deleted = engine.delete_session("test-session".to_string()).unwrap();
    assert_eq!(deleted.id, "test-session");
}

#[tokio::test]
async fn test_task_lifecycle() {
    let (engine, _temp_dir) = create_test_engine().await;

    // Setup: register app and create session
    let app_attr = ApplicationAttributes {
        shim: Shim::Host,
        image: None,
        description: None,
        labels: vec![],
        command: Some("/bin/test".to_string()),
        arguments: vec![],
        environments: std::collections::HashMap::new(),
        working_directory: None,
        max_instances: 10,
        delay_release: Duration::seconds(0),
        schema: None,
        url: None,
        installer: None,
    };
    engine
        .register_application("test-app".to_string(), app_attr)
        .unwrap();

    let ssn_attr = SessionAttributes {
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 0,
        max_instances: None,
        priority: 0,
        resreq: None,
    };
    engine.create_session(ssn_attr).unwrap();

    // Create task with input
    let input = Bytes::from("test input data");
    let task = engine
        .create_task("test-session".to_string(), Some(input.clone()), None)
        .unwrap();
    assert_eq!(task.id, 1);
    assert_eq!(task.state, TaskState::Pending);
    assert_eq!(task.input, Some(input));

    // Get task
    let gid = TaskGID {
        ssn_id: "test-session".to_string(),
        task_id: 1,
    };
    let task2 = engine.get_task(gid.clone()).unwrap();
    assert_eq!(task2.id, 1);

    // Update task state
    let task3 = engine
        .update_task_state(task_snapshot(gid.clone()), TaskState::Running, None)
        .unwrap();
    assert_eq!(task3.state, TaskState::Running);

    // Update task result
    let output = Bytes::from("test output data");
    let result = TaskResult {
        state: TaskState::Succeed,
        output: Some(output.clone()),
        message: None,
    };
    let task4 = engine
        .update_task_result(task_snapshot(gid.clone()), result)
        .unwrap();
    assert_eq!(task4.state, TaskState::Succeed);
    assert_eq!(task4.output, Some(output));

    // Find tasks
    let tasks = engine
        .find_task_metadata(&TaskFilter::by_session("test-session"))
        .unwrap();
    assert_eq!(tasks.len(), 1);

    // Create another task
    let task5 = engine
        .create_task("test-session".to_string(), None, None)
        .unwrap();
    assert_eq!(task5.id, 2);

    // Complete second task
    let gid2 = TaskGID {
        ssn_id: "test-session".to_string(),
        task_id: 2,
    };
    engine
        .update_task_state(task_snapshot(gid2), TaskState::Succeed, None)
        .unwrap();

    // Now we can close the session
    let closed = engine.close_session("test-session".to_string()).unwrap();
    assert_eq!(closed.status.state, SessionState::Closed);
}

#[tokio::test]
async fn test_register_application_already_exists() {
    let (engine, _temp_dir) = create_test_engine().await;

    let attr = ApplicationAttributes {
        shim: Shim::Host,
        image: Some("test-image".to_string()),
        description: Some("Test application".to_string()),
        labels: vec![],
        command: Some("/bin/test".to_string()),
        arguments: vec![],
        environments: std::collections::HashMap::new(),
        working_directory: None,
        max_instances: 10,
        delay_release: Duration::seconds(0),
        schema: None,
        url: None,
        installer: None,
    };

    engine
        .register_application("test-app".to_string(), attr.clone())
        .unwrap();

    let result = engine.register_application("test-app".to_string(), attr);

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(matches!(err, FlameError::AlreadyExist(_)));
}

#[tokio::test]
async fn test_create_session_already_exists() {
    let (engine, _temp_dir) = create_test_engine().await;

    let app_attr = ApplicationAttributes {
        shim: Shim::Host,
        image: None,
        description: None,
        labels: vec![],
        command: Some("/bin/test".to_string()),
        arguments: vec![],
        environments: std::collections::HashMap::new(),
        working_directory: None,
        max_instances: 10,
        delay_release: Duration::seconds(0),
        schema: None,
        url: None,
        installer: None,
    };
    engine
        .register_application("test-app".to_string(), app_attr)
        .unwrap();

    let ssn_attr = SessionAttributes {
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 0,
        max_instances: None,
        priority: 0,
        resreq: None,
    };

    engine.create_session(ssn_attr.clone()).unwrap();

    let result = engine.create_session(ssn_attr);

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(matches!(err, FlameError::AlreadyExist(_)));
}

#[tokio::test]
async fn test_close_session_with_pending_tasks() {
    let (engine, _temp_dir) = create_test_engine().await;

    let app_attr = ApplicationAttributes {
        shim: Shim::Host,
        image: None,
        description: None,
        labels: vec![],
        command: Some("/bin/test".to_string()),
        arguments: vec![],
        environments: std::collections::HashMap::new(),
        working_directory: None,
        max_instances: 10,
        delay_release: Duration::seconds(0),
        schema: None,
        url: None,
        installer: None,
    };
    engine
        .register_application("test-app".to_string(), app_attr)
        .unwrap();

    let ssn_attr = SessionAttributes {
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 0,
        max_instances: None,
        priority: 0,
        resreq: None,
    };
    engine.create_session(ssn_attr).unwrap();

    let task1 = engine
        .create_task("test-session".to_string(), None, None)
        .unwrap();
    assert_eq!(task1.state, TaskState::Pending);

    let task2 = engine
        .create_task("test-session".to_string(), None, None)
        .unwrap();
    assert_eq!(task2.state, TaskState::Pending);

    let closed = engine.close_session("test-session".to_string()).unwrap();
    assert_eq!(closed.status.state, SessionState::Closed);

    let task1_after = engine.get_task(task1.gid()).unwrap();
    assert_eq!(task1_after.state, TaskState::Cancelled);

    let task2_after = engine.get_task(task2.gid()).unwrap();
    assert_eq!(task2_after.state, TaskState::Cancelled);

    engine.delete_session("test-session".to_string()).unwrap();
}

#[tokio::test]
async fn test_close_session_with_running_tasks() {
    let (engine, _temp_dir) = create_test_engine().await;

    let app_attr = ApplicationAttributes {
        shim: Shim::Host,
        image: None,
        description: None,
        labels: vec![],
        command: Some("/bin/test".to_string()),
        arguments: vec![],
        environments: std::collections::HashMap::new(),
        working_directory: None,
        max_instances: 10,
        delay_release: Duration::seconds(0),
        schema: None,
        url: None,
        installer: None,
    };
    engine
        .register_application("test-app".to_string(), app_attr)
        .unwrap();

    let ssn_attr = SessionAttributes {
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 0,
        max_instances: None,
        priority: 0,
        resreq: None,
    };
    engine.create_session(ssn_attr).unwrap();

    let task = engine
        .create_task("test-session".to_string(), None, None)
        .unwrap();

    engine
        .update_task_state(task.clone(), TaskState::Running, None)
        .unwrap();

    let result = engine.close_session("test-session".to_string());
    assert!(result.is_err());
}

#[tokio::test]
async fn test_node_crud() {
    let (engine, _temp_dir) = create_test_engine().await;

    let node = Node {
        name: "test-node".to_string(),
        state: NodeState::Ready,
        capacity: ResourceRequirement {
            cpu: 8,
            memory: 16384,
            gpu: 0,
        },
        allocatable: ResourceRequirement {
            cpu: 6,
            memory: 12288,
            gpu: 0,
        },
        info: NodeInfo {
            arch: "x86_64".to_string(),
            os: "linux".to_string(),
            ..Default::default()
        },
        shims: Vec::new(),
        creation_time: Default::default(),
    };

    let created = engine.create_node(&node).unwrap();
    assert_eq!(created.name, "test-node");

    let found = engine.get_node("test-node").unwrap();
    assert!(found.is_some());
    let found = found.unwrap();
    assert_eq!(found.name, "test-node");
    assert_eq!(found.capacity.cpu, 8);

    let mut updated_node = node.clone();
    updated_node.state = NodeState::NotReady;
    let updated = engine.update_node(&updated_node).unwrap();
    assert_eq!(updated.state, NodeState::NotReady);

    let nodes = engine.find_nodes().unwrap();
    assert_eq!(nodes.len(), 1);

    engine.delete_node("test-node").unwrap();
    let deleted = engine.get_node("test-node").unwrap();
    assert!(deleted.is_none());
}

#[tokio::test]
async fn test_executor_crud() {
    let (engine, _temp_dir) = create_test_engine().await;

    let node = Node {
        name: "exec-test-node".to_string(),
        state: NodeState::Ready,
        capacity: ResourceRequirement {
            cpu: 4,
            memory: 8192,
            gpu: 0,
        },
        allocatable: ResourceRequirement {
            cpu: 4,
            memory: 8192,
            gpu: 0,
        },
        info: NodeInfo {
            arch: "x86_64".to_string(),
            os: "linux".to_string(),
            ..Default::default()
        },
        shims: Vec::new(),
        creation_time: Default::default(),
    };
    engine.create_node(&node).unwrap();

    let executor = crate::apis::Executor {
        volumes: Default::default(),
        id: "exec-1".to_string(),
        node: "exec-test-node".to_string(),
        resreq: ResourceRequirement {
            cpu: 1,
            memory: 1024,
            gpu: 0,
        },
        shim: Shim::Host,
        application: "test-app".to_string(),
        task_id: None,
        ssn_id: None,
        signal: None,
        attributes: Default::default(),
        creation_time: Utc::now(),
        latest_updated_timestamp: Utc::now(),
        state: ExecutorState::Void,
    };

    let created = engine.create_executor(&executor).unwrap();
    assert_eq!(created.id, "exec-1");
    assert_eq!(created.application, "test-app");

    let found = engine.get_executor(&"exec-1".to_string()).unwrap();
    assert!(found.is_some());
    assert_eq!(found.unwrap().application, "test-app");

    let updated = engine
        .update_executor_state(&"exec-1".to_string(), ExecutorState::Idle)
        .unwrap();
    assert_eq!(updated.state, ExecutorState::Idle);
    assert_eq!(updated.application, "test-app");

    let executors = engine.find_executors(None).unwrap();
    assert_eq!(executors.len(), 1);
    assert_eq!(executors[0].application, "test-app");

    let by_node = engine.find_executors(Some("exec-test-node")).unwrap();
    assert_eq!(by_node.len(), 1);

    let by_other = engine.find_executors(Some("other-node")).unwrap();
    assert_eq!(by_other.len(), 0);

    engine.delete_executor(&"exec-1".to_string()).unwrap();
    let deleted = engine.get_executor(&"exec-1".to_string()).unwrap();
    assert!(deleted.is_none());
}

#[tokio::test]
async fn test_node_delete_cascades_to_executors() {
    let (engine, _temp_dir) = create_test_engine().await;

    let node = Node {
        name: "cascade-node".to_string(),
        state: NodeState::Ready,
        capacity: ResourceRequirement {
            cpu: 4,
            memory: 8192,
            gpu: 0,
        },
        allocatable: ResourceRequirement {
            cpu: 4,
            memory: 8192,
            gpu: 0,
        },
        info: NodeInfo {
            arch: "x86_64".to_string(),
            os: "linux".to_string(),
            ..Default::default()
        },
        shims: Vec::new(),
        creation_time: Default::default(),
    };
    engine.create_node(&node).unwrap();

    for i in 1..=3 {
        let executor = crate::apis::Executor {
            volumes: Default::default(),
            id: format!("cascade-exec-{i}"),
            node: "cascade-node".to_string(),
            resreq: ResourceRequirement {
                cpu: 1,
                memory: 1024,
                gpu: 0,
            },
            shim: Shim::Host,
            application: "test-app".to_string(),
            task_id: None,
            ssn_id: None,
            signal: None,
            attributes: Default::default(),
            creation_time: Utc::now(),
            latest_updated_timestamp: Utc::now(),
            state: ExecutorState::Void,
        };
        engine.create_executor(&executor).unwrap();
    }

    let executors = engine.find_executors(Some("cascade-node")).unwrap();
    assert_eq!(executors.len(), 3);

    engine.delete_node("cascade-node").unwrap();

    let executors = engine.find_executors(None).unwrap();
    assert_eq!(executors.len(), 0);
}

async fn engine_with_session(id: &str) -> (Arc<FilesystemEngine>, TempDir) {
    let (engine, dir) = create_test_engine().await;
    let app_attr = ApplicationAttributes {
        shim: Shim::Host,
        image: None,
        description: None,
        labels: vec![],
        command: Some("/bin/test".to_string()),
        arguments: vec![],
        environments: std::collections::HashMap::new(),
        working_directory: None,
        max_instances: 10,
        delay_release: Duration::seconds(0),
        schema: None,
        url: None,
        installer: None,
    };
    engine
        .register_application("test-app".to_string(), app_attr)
        .unwrap();
    engine
        .create_session(SessionAttributes {
            id: id.to_string(),
            application: "test-app".to_string(),
            ..Default::default()
        })
        .unwrap();
    (Arc::new(engine), dir)
}

fn gid(ssn: &str, task_id: TaskID) -> TaskGID {
    TaskGID {
        ssn_id: ssn.to_string(),
        task_id,
    }
}

fn test_node_named(name: &str) -> Node {
    let resreq = ResourceRequirement {
        cpu: 4,
        memory: 8192,
        gpu: 0,
    };
    Node {
        name: name.to_string(),
        state: NodeState::Ready,
        capacity: resreq.clone(),
        allocatable: resreq,
        info: NodeInfo {
            arch: "x86_64".to_string(),
            os: "linux".to_string(),
            ..Default::default()
        },
        shims: Vec::new(),
        creation_time: Default::default(),
    }
}

fn test_executor_on(id: &str, node: &str) -> Executor {
    Executor {
        volumes: Default::default(),
        id: id.to_string(),
        node: node.to_string(),
        resreq: ResourceRequirement {
            cpu: 1,
            memory: 1024,
            gpu: 0,
        },
        shim: Shim::Host,
        application: "test-app".to_string(),
        task_id: None,
        ssn_id: None,
        signal: None,
        attributes: Default::default(),
        creation_time: Utc::now(),
        latest_updated_timestamp: Utc::now(),
        state: ExecutorState::Void,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_executor_moves_and_node_deletes_do_not_deadlock() {
    let (engine, _dir) = create_test_engine().await;
    let engine = Arc::new(engine);
    let shared_engine = engine.clone();
    for node in ["node-a", "node-b"] {
        engine.create_node(&test_node_named(node)).unwrap();
    }
    engine
        .create_executor(&test_executor_on("mover", "node-a"))
        .unwrap();

    let workload = async {
        let mut tasks = vec![];
        for round in 0..20 {
            let target = if round % 2 == 0 { "node-b" } else { "node-a" };
            let engine = Arc::clone(&shared_engine);
            tasks.push(tokio::task::spawn_blocking(move || {
                let _ = engine.update_executor(&test_executor_on("mover", target));
            }));
            let engine = Arc::clone(&shared_engine);
            tasks.push(tokio::task::spawn_blocking(move || {
                let _ = engine.update_executor_state(&"mover".to_string(), ExecutorState::Idle);
                let _ = engine.get_executor(&"mover".to_string());
                let _ = engine.find_executors(None);
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), workload)
        .await
        .expect("executor moves deadlocked");

    // Exactly one copy of the executor remains, on the node it last moved to.
    let all = engine.find_executors(None).unwrap();
    assert_eq!(all.len(), 1);
    let stored = engine.get_executor(&"mover".to_string()).unwrap().unwrap();
    assert_eq!(stored.node, all[0].node);

    let deleting = engine.clone();
    let node = stored.node.clone();
    within_a_second(tokio::task::spawn_blocking(move || {
        deleting.delete_node(&node)
    }))
    .await
    .expect("node delete deadlocked")
    .unwrap()
    .unwrap();
    assert!(engine.get_executor(&"mover".to_string()).unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_application_create_admits_one() {
    let (engine, _dir) = create_test_engine().await;
    let engine = Arc::new(engine);
    let attempts = (0..8).map(|_| {
        let engine = engine.clone();
        tokio::task::spawn_blocking(move || {
            engine.register_application("race-app".to_string(), ApplicationAttributes::default())
        })
    });
    let mut results = vec![];
    for attempt in attempts.collect::<Vec<_>>() {
        results.push(attempt.await);
    }
    let admitted = results
        .iter()
        .filter(|r| r.as_ref().unwrap().is_ok())
        .count();
    assert_eq!(admitted, 1, "exactly one concurrent create must win");
    assert!(engine.get_application("race-app".to_string()).is_ok());
}

#[tokio::test]
async fn test_create_session_rejects_empty_application() {
    let (engine, dir) = create_test_engine().await;
    let error = engine
        .create_session(SessionAttributes {
            id: "empty-app".to_string(),
            application: String::new(),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(error, FlameError::InvalidConfig(_)));
    assert!(!dir.path().join("sessions/empty-app").exists());
}

#[tokio::test]
async fn test_missing_entities_are_not_cached() {
    let (engine, _dir) = create_test_engine().await;
    assert!(engine.get_node("ghost").unwrap().is_none());
    assert!(engine.get_executor(&"ghost".to_string()).unwrap().is_none());
    assert!(matches!(
        engine.get_application("ghost".to_string()),
        Err(FlameError::NotFound(_))
    ));
    assert!(engine.nodes.read().unwrap().is_empty());
    assert!(engine.executors.read().unwrap().is_empty());
    assert!(engine.applications.read().unwrap().is_empty());
}

#[tokio::test]
async fn test_executor_requires_existing_node_and_failed_create_leaves_no_entry() {
    let (engine, _dir) = create_test_engine().await;
    let error = engine
        .create_executor(&test_executor_on("orphan", "no-such-node"))
        .unwrap_err();
    assert!(matches!(error, FlameError::NotFound(_)));
    assert!(engine.executors.read().unwrap().is_empty());
    assert!(engine
        .get_executor(&"orphan".to_string())
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_deleted_application_can_be_registered_again() {
    let (engine, _dir) = create_test_engine().await;
    let name = "cycle-app".to_string();
    engine
        .register_application(name.clone(), ApplicationAttributes::default())
        .unwrap();
    engine
        .update_application_state(name.clone(), ApplicationState::Disabled)
        .unwrap();
    engine.delete_application(name.clone()).unwrap();
    assert!(engine.applications.read().unwrap().is_empty());
    assert!(matches!(
        engine.get_application(name.clone()),
        Err(FlameError::NotFound(_))
    ));

    let again = engine
        .register_application(name.clone(), ApplicationAttributes::default())
        .unwrap();
    assert_eq!(again.version, 1);
    assert!(matches!(
        engine.register_application(name, ApplicationAttributes::default()),
        Err(FlameError::AlreadyExist(_))
    ));
}

#[tokio::test]
async fn test_restart_loads_entities_once() {
    let dir = TempDir::new().unwrap();
    let url = format!("filesystem://{}", dir.path().display());
    {
        let engine = FilesystemEngine::new_ptr(&url).unwrap();
        engine
            .register_application("restart-app".to_string(), ApplicationAttributes::default())
            .unwrap();
        engine
            .create_node(&test_node_named("restart-node"))
            .unwrap();
        engine
            .create_executor(&test_executor_on("restart-exec", "restart-node"))
            .unwrap();
        engine
            .create_session(SessionAttributes {
                id: "restart-ssn".to_string(),
                application: "restart-app".to_string(),
                ..Default::default()
            })
            .unwrap();
    }

    let engine = FilesystemEngine::new_ptr(&url).unwrap();
    assert!(engine.get_application("restart-app".to_string()).is_ok());
    assert!(engine.get_node("restart-node").unwrap().is_some());
    let executor = engine
        .get_executor(&"restart-exec".to_string())
        .unwrap()
        .unwrap();
    assert_eq!(executor.node, "restart-node");
    assert_eq!(
        engine.find_executors(Some("restart-node")).unwrap().len(),
        1
    );
    assert_eq!(engine.find_session_metadata().unwrap().len(), 1);
    assert!(engine.get_session("restart-ssn".to_string()).is_ok());
    assert!(matches!(
        engine.get_session("missing".to_string()),
        Err(FlameError::NotFound(_))
    ));
    assert!(matches!(
        engine.register_application("restart-app".to_string(), ApplicationAttributes::default()),
        Err(FlameError::AlreadyExist(_))
    ));
}

fn within_a_second<F: std::future::IntoFuture>(future: F) -> tokio::time::Timeout<F::IntoFuture> {
    tokio::time::timeout(std::time::Duration::from_secs(1), future)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_creates_get_dense_ids_and_distinct_payloads() {
    let (engine, dir) = engine_with_session("dense").await;

    let mut handles = vec![];
    for i in 0..32u8 {
        let engine = engine.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            engine
                .create_task("dense".to_string(), Some(Bytes::from(vec![i; 16])), None)
                .unwrap()
        }));
    }
    let mut tasks = vec![];
    for handle in handles {
        tasks.push(handle.await.unwrap());
    }

    let mut ids: Vec<_> = tasks.iter().map(|task| task.id).collect();
    ids.sort();
    assert_eq!(ids, (1..=32).collect::<Vec<_>>());

    let url = format!("filesystem://{}", dir.path().display());
    let reopened = FilesystemEngine::new_ptr(&url).unwrap();
    reopened.find_session_metadata().unwrap();
    for task in &tasks {
        let stored = reopened.get_task(gid("dense", task.id)).unwrap();
        assert_eq!(stored.input, task.input, "task {} payload", task.id);
        assert_eq!(stored.state, TaskState::Pending);
    }
}

#[tokio::test]
async fn test_gates_do_not_block_unrelated_operations() {
    let (engine, _dir) = engine_with_session("gates").await;
    for _ in 0..2 {
        engine.create_task("gates".to_string(), None, None).unwrap();
    }
    let shared = engine.session_entry("gates").unwrap();
    let entry = shared.read();

    // Creation commit gate held: updates to existing tasks proceed.
    {
        let _commit = entry.commit.lock();
        let engine = engine.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(engine.update_task_state(
                task_snapshot(gid("gates", 1)),
                TaskState::Running,
                None,
            ))
            .unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(1))
            .expect("update waited for the creation commit gate")
            .unwrap();
    }

    // Another task's lock is held: creation must still commit, and an unrelated
    // task must still update and be read.
    {
        let _held = entry.task_lock(2).write_arc();
        let engine = engine.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| {
                engine.update_task_state(
                    task_snapshot(gid("gates", 1)),
                    TaskState::Succeed,
                    None,
                )?;
                engine.get_task(gid("gates", 1))?;
                engine.create_task("gates".to_string(), None, None)
            })();
            tx.send(result).unwrap();
        });
        let created = rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("unrelated work waited for a held task lock")
            .unwrap();
        assert_eq!(created.id, 3);
    }
}

#[tokio::test]
async fn test_persistent_checksum_mismatch_is_corruption() {
    let (engine, dir) = engine_with_session("corrupt").await;
    engine
        .create_task("corrupt".to_string(), None, None)
        .unwrap();

    let tasks = dir.path().join("sessions/corrupt/tasks.bin");
    let file = fs::OpenOptions::new().write(true).open(&tasks).unwrap();
    // id (8 bytes) + version (4 bytes) precede the checksum.
    file.write_all_at(&[0xFF; 4], 12).unwrap();

    let err = engine.get_task(gid("corrupt", 1)).unwrap_err();
    assert!(err.to_string().contains("checksum mismatch"), "{err}");
}

#[tokio::test]
async fn test_incomplete_tail_is_discarded_before_next_id() {
    let (engine, dir) = engine_with_session("tail").await;
    engine.create_task("tail".to_string(), None, None).unwrap();

    let tasks = dir.path().join("sessions/tail/tasks.bin");
    let file = fs::OpenOptions::new().write(true).open(&tasks).unwrap();
    let record_size = engine.record_size as u64;
    file.write_all_at(&[0xAB; 5], record_size).unwrap();

    let second = engine.create_task("tail".to_string(), None, None).unwrap();
    assert_eq!(second.id, 2);
    assert_eq!(fs::metadata(&tasks).unwrap().len(), 2 * record_size);
    engine.get_task(gid("tail", 2)).unwrap();
}

#[tokio::test]
async fn test_failed_commit_reports_error_and_retry_succeeds() {
    let (engine, dir) = engine_with_session("retry-commit").await;
    let shared = engine.session_entry("retry-commit").unwrap();
    {
        let entry = shared.read();
        let path = dir.path().join("sessions/retry-commit/tasks.bin");
        // A read-only descriptor forces a task-record write failure.
        *entry.files[Part::Tasks as usize].lock().unwrap() = Some(Arc::new(
            super::super::payload::PayloadFile::open(&path, false).unwrap(),
        ));
    }
    let error = engine
        .create_task("retry-commit".into(), None, None)
        .unwrap_err();
    assert!(matches!(error, FlameError::Storage(_)));
    assert!(error.to_string().contains("Failed to commit task record"));
    // Restore write access as a transient storage failure would recover.
    *shared.read().files[Part::Tasks as usize].lock().unwrap() = None;
    let task = engine
        .create_task("retry-commit".into(), None, None)
        .unwrap();
    assert_eq!(task.id, 1);
    assert_eq!(
        engine.get_task(gid("retry-commit", task.id)).unwrap().state,
        TaskState::Pending
    );
}

#[tokio::test]
async fn test_closed_session_retains_no_descriptors_and_stays_readable() {
    let (engine, _dir) = engine_with_session("closing").await;
    let task = engine
        .create_task("closing".to_string(), Some(Bytes::from("data")), None)
        .unwrap();
    let shared = engine.session_entry("closing").unwrap();
    assert!(shared.read().files[Part::Tasks as usize]
        .lock()
        .unwrap()
        .is_some());

    engine.close_session("closing".to_string()).unwrap();
    let retained = |entry: &SessionEntry| {
        entry
            .files
            .iter()
            .filter(|slot| slot.lock().unwrap().is_some())
            .count()
    };
    assert_eq!(retained(&*shared.read()), 0);

    let stored = engine.get_task(gid("closing", task.id)).unwrap();
    assert_eq!(stored.input, Some(Bytes::from("data")));
    assert_eq!(retained(&*shared.read()), 0);
}

#[tokio::test]
async fn test_empty_affinity_writes_no_payload() {
    let (engine, dir) = engine_with_session("affinity").await;
    let task = engine
        .create_task("affinity".to_string(), None, None)
        .unwrap();
    assert!(task.affinity.is_empty());
    assert!(!dir.path().join("sessions/affinity/affinity.bin").exists());

    let stored = engine.get_task(gid("affinity", task.id)).unwrap();
    assert!(stored.affinity.is_empty());
}

#[tokio::test]
async fn test_operations_after_delete_observe_the_tombstone() {
    let (engine, _dir) = engine_with_session("gone").await;
    engine.close_session("gone".to_string()).unwrap();
    engine.delete_session("gone".to_string()).unwrap();

    let err = engine
        .create_task("gone".to_string(), None, None)
        .unwrap_err();
    assert!(matches!(err, FlameError::NotFound(_)), "{err}");
}
#[tokio::test]
async fn test_closed_session_rejects_every_task_mutation_before_payload_write() {
    let (engine, dir) = engine_with_session("closed-writes").await;
    let task = engine
        .create_task("closed-writes".into(), Some(Bytes::from("input")), None)
        .unwrap();
    engine.close_session("closed-writes".into()).unwrap();
    let tasks_path = dir.path().join("sessions/closed-writes/tasks.bin");
    let records = fs::read(&tasks_path).unwrap();
    let output_path = dir.path().join("sessions/closed-writes/outputs.bin");
    let outputs = fs::read(&output_path).unwrap();
    let results = [
        engine
            .create_task("closed-writes".into(), Some(Bytes::from("late")), None)
            .map(|_| ()),
        engine.retry_task(gid("closed-writes", task.id)).map(|_| ()),
        engine
            .update_task_state(
                task_snapshot(gid("closed-writes", task.id)),
                TaskState::Running,
                None,
            )
            .map(|_| ()),
        engine
            .update_task_result(
                task_snapshot(gid("closed-writes", task.id)),
                TaskResult {
                    state: TaskState::Succeed,
                    output: Some(Bytes::from("late output")),
                    message: None,
                },
            )
            .map(|_| ()),
    ];
    for result in results {
        assert!(matches!(result, Err(FlameError::InvalidState(_))));
    }
    assert_eq!(fs::read(&tasks_path).unwrap(), records);
    assert_eq!(fs::read(&output_path).unwrap(), outputs);
    let stored = engine.get_task(gid("closed-writes", task.id)).unwrap();
    assert_eq!(stored.state, TaskState::Cancelled);
    assert_eq!(stored.input, Some(Bytes::from("input")));
}

#[tokio::test]
async fn test_session_entry_json_and_runtime_recovery() {
    let (_engine, dir) = engine_with_session("entry-json").await;
    let path = dir.path().join("sessions/entry-json/metadata");
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(json.as_object().unwrap().len(), 16);
    assert_eq!(json["volumes"], serde_json::json!({}));
    for field in ["dir", "commit", "tasks", "files"] {
        assert!(
            json.get(field).is_none(),
            "runtime field persisted: {field}"
        );
    }
    let reopened =
        FilesystemEngine::new_ptr(&format!("filesystem://{}", dir.path().display())).unwrap();
    reopened.find_session_metadata().unwrap();
    let task = reopened
        .create_task("entry-json".into(), Some(Bytes::from("recovered")), None)
        .unwrap();
    assert_eq!(
        reopened.get_task(gid("entry-json", task.id)).unwrap().input,
        task.input
    );
    reopened.close_session("entry-json".into()).unwrap();
    let closed =
        FilesystemEngine::new_ptr(&format!("filesystem://{}", dir.path().display())).unwrap();
    closed.find_session_metadata().unwrap();
    assert!(matches!(
        closed.retry_task(gid("entry-json", task.id)),
        Err(FlameError::InvalidState(_))
    ));
    assert_eq!(
        closed.get_task(gid("entry-json", task.id)).unwrap().state,
        TaskState::Cancelled
    );
}

#[tokio::test]
async fn test_waiting_reader_rejects_deleted_entry_after_session_id_reuse() {
    let (engine, _dir) = engine_with_session("reuse").await;
    let task = engine.create_task("reuse".into(), None, None).unwrap();
    engine.close_session("reuse".into()).unwrap();
    let reader_engine = engine.clone();
    let (entered, resume, reading) = pause_lookup("reuse", move || {
        reader_engine.get_task(gid("reuse", task.id))
    });
    entered
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    engine.delete_session("reuse".into()).unwrap();
    engine
        .create_session(SessionAttributes {
            id: "reuse".into(),
            application: "test-app".into(),
            ..Default::default()
        })
        .unwrap();
    engine.create_task("reuse".into(), None, None).unwrap();
    resume.send(()).unwrap();
    assert!(matches!(
        reading.join().unwrap(),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        engine.get_task(gid("reuse", 1)).unwrap().state,
        TaskState::Pending
    );
}

/// Pause one worker after it has captured an entry but before taking its gate.
fn pause_lookup<T: Send + 'static>(
    id: &str,
    operation: impl FnOnce() -> T + Send + 'static,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<T>,
) {
    let id = id.to_string();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut paused = false;
        ENTRY_LOOKUP_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |seen| {
                if !paused && seen == id {
                    paused = true;
                    entered_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                }
            }))
        });
        operation()
    });
    (entered_rx, resume_tx, worker)
}

#[tokio::test]
async fn executor_lists_skip_entries_deleted_after_ids_are_captured() {
    for filter in [None, Some("node")] {
        let (engine, _dir) = create_test_engine().await;
        engine.create_node(&test_node_named("node")).unwrap();
        for id in ["deleted", "retained"] {
            engine
                .create_executor(&test_executor_on(id, "node"))
                .unwrap();
        }
        let id = "deleted".to_string();
        let engine = Arc::new(engine);
        let listing_engine = engine.clone();
        let (entered, resume, listing) =
            pause_lookup("deleted", move || listing_engine.find_executors(filter));
        entered
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        engine.delete_executor(&id).unwrap();
        resume.send(()).unwrap();
        let executors = listing.join().unwrap().unwrap();
        assert_eq!(executors.len(), 1);
        assert_eq!(executors[0].id, "retained");
        assert!(engine.get_executor(&id).unwrap().is_none());
    }
}

#[tokio::test]
async fn node_lists_skip_entries_deleted_after_names_are_captured() {
    let (engine, _dir) = create_test_engine().await;
    let engine = Arc::new(engine);
    for name in ["deleted", "retained"] {
        engine.create_node(&test_node_named(name)).unwrap();
    }
    let listing_engine = engine.clone();
    let (entered, resume, listing) = pause_lookup("deleted", move || listing_engine.find_nodes());
    entered
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    engine.delete_node("deleted").unwrap();
    resume.send(()).unwrap();
    let nodes = listing.join().unwrap().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].name, "retained");
}

#[tokio::test]
async fn session_lists_skip_entries_deleted_after_the_snapshot() {
    let (engine, _dir) = engine_with_session("deleted").await;
    engine
        .create_session(SessionAttributes {
            id: "retained".into(),
            application: "test-app".into(),
            ..Default::default()
        })
        .unwrap();
    engine.close_session("deleted".into()).unwrap();
    let listing_engine = engine.clone();
    let (entered, resume, listing) =
        pause_lookup("deleted", move || listing_engine.find_session_metadata());
    entered
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    engine.delete_session("deleted".into()).unwrap();
    resume.send(()).unwrap();
    let sessions = listing.join().unwrap().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "retained");
}

#[tokio::test]
async fn session_lists_propagate_validation_errors_other_than_deletion() {
    let (engine, _dir) = engine_with_session("poisoned").await;
    let listing_engine = engine.clone();
    let (entered, resume, listing) =
        pause_lookup("poisoned", move || listing_engine.find_session_metadata());
    entered
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _registry = engine.sessions.write().unwrap();
        panic!("poison the session registry after the listing snapshot");
    }));
    assert!(poisoned.is_err());
    resume.send(()).unwrap();
    assert!(matches!(
        listing.join().unwrap(),
        Err(FlameError::Storage(_))
    ));
}

#[tokio::test]
async fn session_metadata_loads_all_persisted_headers() {
    let (engine, _dir) = create_test_engine().await;
    engine
        .register_application("order".into(), ApplicationAttributes::default())
        .unwrap();
    for id in ["older", "newer"] {
        engine
            .create_session(SessionAttributes {
                id: id.into(),
                application: "order".into(),
                ..Default::default()
            })
            .unwrap();
    }
    let mut ids = engine
        .find_session_metadata()
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, ["newer", "older"]);
}

#[tokio::test]
async fn task_metadata_filters_exact_ids() {
    let (engine, _dir) = create_test_engine().await;
    engine
        .register_application("tasks".into(), ApplicationAttributes::default())
        .unwrap();
    engine
        .create_session(SessionAttributes {
            id: "tasks".into(),
            application: "tasks".into(),
            ..Default::default()
        })
        .unwrap();
    for _ in 0..3 {
        engine.create_task("tasks".into(), None, None).unwrap();
    }
    let mut filter = TaskFilter::by_session("tasks");
    filter.ids = Some(vec![2]);
    let tasks = engine.find_task_metadata(&filter).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, 2);
}

fn volume(name: &str) -> crate::apis::Volume {
    crate::apis::Volume::new(crate::apis::VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    })
}

#[tokio::test]
async fn volume_lock_does_not_block_other_volumes() {
    let (engine, _directory) = create_test_engine().await;
    let engine = Arc::new(engine);
    let first = engine.create_volume(&volume("first")).unwrap();
    let second = engine.create_volume(&volume("second")).unwrap();
    let entry = engine.volumes.read().unwrap().get("first").unwrap().clone();
    let _guard = entry.lock.write();
    let mut updated = second.clone();
    updated.state = crate::apis::VolumeState::Deleting;
    let worker_engine = engine.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        assert_eq!(worker_engine.get_volume("second").unwrap(), Some(second));
        let updated = worker_engine.update_volume(&updated).unwrap();
        worker_engine.delete_volume(&updated.id).unwrap();
        worker_engine.create_volume(&volume("third")).unwrap();
        done_tx.send(()).unwrap();
    });
    done_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("an unrelated volume must not wait for the locked volume");
    // Requests for the locked volume still wait for its own write guard.
    let worker_engine = engine.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let _ = done_tx.send(worker_engine.get_volume(first.name()));
    });
    started_rx.recv().unwrap();
    assert!(done_rx
        .recv_timeout(std::time::Duration::from_millis(20))
        .is_err());
}

#[tokio::test]
async fn failed_volume_create_releases_name_and_identity_reservations() {
    let (engine, directory) = create_test_engine().await;
    let path = directory.path().join("volumes");
    fs::write(&path, b"not a directory").unwrap();
    let candidate = volume("workspace");
    assert!(engine.create_volume(&candidate).is_err());
    assert!(engine.volumes.read().unwrap().is_empty());
    fs::remove_file(path).unwrap();
    assert_eq!(engine.create_volume(&candidate).unwrap(), candidate);
}

#[tokio::test]
async fn volume_concurrent_updates_preserve_deleting_and_identity() {
    let (engine, _directory) = create_test_engine().await;
    let original = engine.create_volume(&volume("workspace")).unwrap();
    let mut left = original.clone();
    left.state = crate::apis::VolumeState::Deleting;
    let mut right = original.clone();
    right.state = crate::apis::VolumeState::Failed;
    let engine = Arc::new(engine);
    let left_engine = engine.clone();
    let right_engine = engine.clone();
    let left = std::thread::spawn(move || left_engine.update_volume(&left));
    let right = std::thread::spawn(move || right_engine.update_volume(&right));
    let (left, right) = (left.join().unwrap(), right.join().unwrap());
    assert_eq!(left.unwrap().id, original.id);
    assert_eq!(right.unwrap().id, original.id);
    assert_eq!(
        engine.get_volume("workspace").unwrap().unwrap().state,
        crate::apis::VolumeState::Deleting
    );
}

#[tokio::test]
async fn stale_volume_update_cannot_revert_deleting_but_can_resolve_backend() {
    let (engine, _directory) = create_test_engine().await;
    let original = engine.create_volume(&volume("workspace")).unwrap();
    let mut deleting = original.clone();
    deleting.state = crate::apis::VolumeState::Deleting;
    let mut stale = original;
    stale.state = crate::apis::VolumeState::Ready;
    stale.driver_name = Some("nfs.csi.k8s.io".into());
    stale.volume_handle = Some("opaque".into());
    stale.volume_context = [("share".into(), "/workspace".into())].into();
    stale.capacity_bytes = Some(2048);
    let engine = Arc::new(engine);
    let stale_engine = engine.clone();
    let stale_snapshot = stale.clone();
    let (entered, resume, stale_update) = pause_lookup("workspace", move || {
        stale_engine.update_volume(&stale_snapshot)
    });
    entered
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        engine.update_volume(&deleting).unwrap().state,
        crate::apis::VolumeState::Deleting
    );
    resume.send(()).unwrap();
    let updated = stale_update.join().unwrap().unwrap();
    stale.state = crate::apis::VolumeState::Deleting;
    assert_eq!(updated, stale);
    assert_eq!(engine.get_volume("workspace").unwrap(), Some(updated));
}

#[tokio::test]
async fn waiting_volume_delete_does_not_unlink_same_name_replacement() {
    let (engine, directory) = create_test_engine().await;
    let original = engine.create_volume(&volume("workspace")).unwrap();
    let engine = Arc::new(engine);
    let stale_engine = engine.clone();
    let stale_id = original.id.clone();
    let (entered, resume, stale) =
        pause_lookup("workspace", move || stale_engine.delete_volume(&stale_id));
    entered
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    engine.delete_volume(&original.id).unwrap();
    let replacement = engine.create_volume(&volume("workspace")).unwrap();
    resume.send(()).unwrap();
    stale.join().unwrap().unwrap();
    engine.delete_volume(&original.id).unwrap();
    engine.delete_volume("workspace").unwrap();
    assert_eq!(
        engine.get_volume("workspace").unwrap(),
        Some(replacement.clone())
    );
    let persisted: crate::apis::Volume =
        serde_json::from_slice(&fs::read(directory.path().join("volumes/workspace.json")).unwrap())
            .unwrap();
    assert_eq!(persisted, replacement);
}

#[tokio::test]
async fn waiting_volume_reader_rejects_deleted_entry_after_name_reuse() {
    let (engine, _directory) = create_test_engine().await;
    let original = engine.create_volume(&volume("workspace")).unwrap();
    let engine = Arc::new(engine);
    let reader_engine = engine.clone();
    let (entered, resume, reading) =
        pause_lookup("workspace", move || reader_engine.get_volume("workspace"));
    entered
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    engine.delete_volume(&original.id).unwrap();
    let replacement = engine.create_volume(&volume("workspace")).unwrap();
    assert_ne!(original.id, replacement.id);
    resume.send(()).unwrap();
    assert!(matches!(
        reading.join().unwrap(),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(engine.get_volume("workspace").unwrap(), Some(replacement));
}

#[tokio::test]
async fn volume_names_are_canonical_across_create_update_lookup_and_restart() {
    let (engine, directory) = create_test_engine().await;
    let mut request = volume("Workspace");
    assert_eq!(request.name(), "workspace");
    request.attributes.name = "WORKspace".into();
    let original = engine.create_volume(&request).unwrap();
    assert_eq!(original.name(), "workspace");
    let path = directory.path().join("volumes/workspace.json");
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        engine.create_volume(&volume("WORKSPACE")),
        Err(FlameError::AlreadyExist(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        engine.get_volume("WoRkSpAcE").unwrap(),
        Some(original.clone())
    );
    let mut changing = original.clone();
    changing.attributes.name = "WORKSPACE".into();
    changing.state = crate::apis::VolumeState::Deleting;
    let updated = engine.update_volume(&changing).unwrap();
    assert_eq!(updated.name(), "workspace");
    let restarted =
        FilesystemEngine::new_ptr(&format!("fs://{}", directory.path().display())).unwrap();
    assert_eq!(
        restarted.get_volume("WORKSPACE").unwrap(),
        Some(updated.clone())
    );
    restarted.delete_volume(&updated.id).unwrap();
    assert!(restarted.get_volume("workspace").unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_volume_case_aliases_reserve_one_canonical_name() {
    let (engine, directory) = create_test_engine().await;
    let engine = Arc::new(engine);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for name in ["workspace", "Workspace"] {
        let engine = engine.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::task::spawn_blocking(move || {
            let request = volume(name);
            barrier.wait();
            engine.create_volume(&request)
        }));
    }
    let first = tasks.remove(0).await.unwrap();
    let second = tasks.remove(0).await.unwrap();
    assert_ne!(first.is_ok(), second.is_ok());
    let winner = first.or(second).unwrap();
    assert_eq!(winner.name(), "workspace");
    assert_eq!(
        engine.find_volume_metadata(None).unwrap().items,
        vec![winner.clone()]
    );
    assert_eq!(
        fs::read_dir(directory.path().join("volumes"))
            .unwrap()
            .count(),
        1
    );
    let restarted =
        FilesystemEngine::new_ptr(&format!("fs://{}", directory.path().display())).unwrap();
    assert_eq!(restarted.get_volume("WORKSPACE").unwrap(), Some(winner));
}
