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

use rpc::flame::v1 as rpc;

use super::types::*;
use super::{Volume, VolumeAttributes, VolumeMount, VolumeState};

impl From<RegisterNodeResult> for rpc::RegisterNodeResult {
    fn from(result: RegisterNodeResult) -> Self {
        match result {
            RegisterNodeResult::Ok => Self::Ok,
            RegisterNodeResult::InventoryMismatch => Self::InventoryMismatch,
        }
    }
}

impl From<ResourceRequirement> for rpc::ResourceRequirement {
    fn from(req: ResourceRequirement) -> Self {
        Self {
            cpu: req.cpu,
            memory: req.memory,
            gpu: req.gpu,
        }
    }
}

impl From<NodeInfo> for rpc::NodeInfo {
    fn from(info: NodeInfo) -> Self {
        Self {
            arch: info.arch,
            os: info.os,
            kernel_version: info.kernel_version,
            os_image: info.os_image,
            network_interfaces: info
                .network_interfaces
                .into_iter()
                .map(Into::into)
                .collect(),
            pci_devices: info.pci_devices.into_iter().map(Into::into).collect(),
            volume_drivers: info.volume_drivers.into_iter().collect(),
        }
    }
}

impl From<NodeNetworkInterface> for rpc::NodeNetworkInterface {
    fn from(info: NodeNetworkInterface) -> Self {
        Self {
            name: info.name,
            index: info.index,
            mac_address: info.mac_address,
            addresses: info.addresses,
            mtu: info.mtu,
            state: info.state,
            pci_address: info.pci_address,
        }
    }
}

impl From<NodePciDevice> for rpc::NodePciDevice {
    fn from(info: NodePciDevice) -> Self {
        Self {
            address: info.address,
            vendor_id: info.vendor_id,
            device_id: info.device_id,
            class_id: info.class_id,
            driver: info.driver,
            numa_node: info.numa_node,
        }
    }
}

impl From<NodeState> for rpc::NodeState {
    fn from(state: NodeState) -> Self {
        match state {
            NodeState::Unknown => rpc::NodeState::Unknown,
            NodeState::Ready => rpc::NodeState::Ready,
            NodeState::NotReady => rpc::NodeState::NotReady,
        }
    }
}

impl From<NodeState> for i32 {
    fn from(state: NodeState) -> Self {
        match state {
            NodeState::Unknown => 0,
            NodeState::Ready => 1,
            NodeState::NotReady => 2,
        }
    }
}

/// Build one consistent status for registration, API reads, and heartbeat reports.
impl From<&Node> for rpc::NodeStatus {
    fn from(node: &Node) -> Self {
        let mut addresses = Vec::new();
        if !node.name.is_empty() {
            addresses.push(rpc::NodeAddress {
                r#type: "Hostname".to_string(),
                address: node.name.clone(),
            });
        }
        let ips: std::collections::BTreeSet<std::net::IpAddr> = node
            .info
            .network_interfaces
            .iter()
            .flat_map(|interface| &interface.addresses)
            .filter_map(|address| address.split('/').next()?.parse().ok())
            .filter(|address: &std::net::IpAddr| {
                !address.is_loopback() && !address.is_unspecified()
            })
            .filter(|address| match address {
                std::net::IpAddr::V4(address) => !address.is_link_local(),
                std::net::IpAddr::V6(address) => !address.is_unicast_link_local(),
            })
            .collect();
        // These are addresses assigned to the node, not inferred public/NAT addresses.
        addresses.extend(ips.into_iter().map(|address| rpc::NodeAddress {
            r#type: "InternalIP".to_string(),
            address: address.to_string(),
        }));
        Self {
            state: node.state.into(),
            capacity: Some(node.capacity.clone().into()),
            allocatable: Some(node.allocatable.clone().into()),
            info: Some(node.info.clone().into()),
            addresses,
            last_heartbeat_time: 0,
        }
    }
}

impl From<Node> for rpc::Node {
    fn from(node: Node) -> Self {
        let status = Some(rpc::NodeStatus::from(&node));

        Self {
            metadata: Some(rpc::Metadata {
                id: node.name.clone(),
                name: node.name.clone(),
                version: None,
            }),
            spec: Some(rpc::NodeSpec {
                hostname: node.name.clone(),
                shims: node.shims.iter().map(|shim| i32::from(*shim)).collect(),
            }),
            status,
        }
    }
}

impl From<&Node> for rpc::Node {
    fn from(node: &Node) -> Self {
        rpc::Node::from(node.clone())
    }
}

impl From<Event> for rpc::Event {
    fn from(event: Event) -> Self {
        Self {
            code: event.code,
            message: event.message,
            creation_time: event.creation_time.timestamp_millis(),
        }
    }
}

impl From<FlameResult> for rpc::Result {
    fn from(result: FlameResult) -> Self {
        Self {
            return_code: result.return_code,
            message: result.message,
        }
    }
}

impl From<TaskContext> for rpc::TaskContext {
    fn from(ctx: TaskContext) -> Self {
        Self {
            task_id: ctx.task_id.clone(),
            session_id: ctx.session_id.clone(),
            input: ctx.input.map(|d| d.into()),
        }
    }
}

impl From<SessionContext> for rpc::SessionContext {
    fn from(ctx: SessionContext) -> Self {
        Self {
            session_id: ctx.session_id.clone(),
            application: Some(ctx.application.into()),
            common_data: ctx.common_data.map(|d| d.into()),
            tokens: ctx.tokens,
            volumes: ctx
                .volumes
                .into_iter()
                .map(|(name, mount)| (name, mount.into()))
                .collect(),
            batch_size: ctx.batch_size,
        }
    }
}

impl From<ApplicationContext> for rpc::ApplicationContext {
    fn from(ctx: ApplicationContext) -> Self {
        Self {
            name: ctx.name.clone(),
            shim: rpc::Shim::from(ctx.shim).into(),
            image: ctx.image.clone(),
            command: ctx.command.clone(),
            working_directory: ctx.working_directory.clone(),
            url: ctx.url.clone(),
            installer: ctx.installer.clone(),
        }
    }
}

impl From<Task> for rpc::Task {
    fn from(task: Task) -> Self {
        rpc::Task::from(&task)
    }
}

impl From<&Task> for rpc::Task {
    fn from(task: &Task) -> Self {
        let metadata = Some(rpc::Metadata {
            id: task.id.to_string(),
            name: task.id.to_string(),
            version: None,
        });

        let spec = Some(rpc::TaskSpec {
            session_id: task.ssn_id.to_string(),
            input: task.input.clone().map(TaskInput::into),
            output: task.output.clone().map(TaskOutput::into),
            affinity: task.affinity.iter().map(|key| key.to_vec()).collect(),
        });
        let status = Some(rpc::TaskStatus {
            state: task.state as i32,
            creation_time: task.creation_time.timestamp_millis(),
            completion_time: task.completion_time.map(|s| s.timestamp_millis()),
            events: task.events.clone().into_iter().map(Event::into).collect(),
        });
        rpc::Task {
            metadata,
            spec,
            status,
        }
    }
}

impl From<Session> for rpc::Session {
    fn from(ssn: Session) -> Self {
        rpc::Session::from(&ssn)
    }
}

impl From<&Session> for rpc::Session {
    fn from(ssn: &Session) -> Self {
        let mut status = rpc::SessionStatus {
            state: ssn.status.state as i32,
            creation_time: ssn.creation_time.timestamp_millis(),
            completion_time: ssn.completion_time.map(|s| s.timestamp_millis()),
            failed: 0,
            pending: 0,
            running: 0,
            succeed: 0,
            cancelled: 0,
            events: ssn.events.clone().into_iter().map(Event::into).collect(),
        };
        for state in [
            TaskState::Pending,
            TaskState::Running,
            TaskState::Succeed,
            TaskState::Failed,
            TaskState::Cancelled,
        ] {
            let count = i32::try_from(ssn.task_counts.get(state)).unwrap_or(i32::MAX);
            match state {
                TaskState::Pending => status.pending = count,
                TaskState::Running => status.running = count,
                TaskState::Succeed => status.succeed = count,
                TaskState::Failed => status.failed = count,
                TaskState::Cancelled => status.cancelled = count,
            }
        }

        rpc::Session {
            metadata: Some(rpc::Metadata {
                id: ssn.id.to_string(),
                name: ssn.id.to_string(),
                version: None,
            }),
            spec: Some(rpc::SessionSpec {
                recoverable: Some(ssn.recoverable),
                application: ssn.application.clone(),
                volumes: ssn
                    .volumes
                    .iter()
                    .map(|(name, mount)| (name.clone(), mount.clone().into()))
                    .collect(),
                common_data: ssn.common_data.clone().map(CommonData::into),
                // Frontend resources must not expose service credentials. The
                // backend injects them only into the bound executor context.
                tokens: Default::default(),
                min_instances: ssn.min_instances,
                max_instances: ssn.max_instances,
                batch_size: ssn.batch_size,
                priority: ssn.priority,
                resreq: ssn.resreq.clone().map(rpc::ResourceRequirement::from),
            }),
            status: Some(status),
        }
    }
}

impl From<ApplicationSchema> for rpc::ApplicationSchema {
    fn from(schema: ApplicationSchema) -> Self {
        Self {
            input: schema.input,
            output: schema.output,
            common_data: schema.common_data,
        }
    }
}

impl From<Application> for rpc::Application {
    fn from(app: Application) -> Self {
        rpc::Application::from(&app)
    }
}

impl From<&Application> for rpc::Application {
    fn from(app: &Application) -> Self {
        let spec = Some(rpc::ApplicationSpec {
            shim: rpc::Shim::from(app.shim).into(),
            image: app.image.clone(),
            description: app.description.clone(),
            labels: app.labels.clone(),
            command: app.command.clone(),
            arguments: app.arguments.to_vec(),
            environments: app
                .environments
                .clone()
                .into_iter()
                .map(|(k, v)| rpc::Environment { name: k, value: v })
                .collect(),
            working_directory: app.working_directory.clone(),
            max_instances: Some(app.max_instances),
            delay_release: Some(app.delay_release.num_seconds()),
            schema: app.schema.clone().map(rpc::ApplicationSchema::from),
            url: app.url.clone(),
            installer: app.installer.clone(),
        });
        let metadata = Some(rpc::Metadata {
            id: app.name.clone(),
            name: app.name.clone(),
            version: None,
        });

        let status = Some(rpc::ApplicationStatus {
            state: app.state.into(),
            creation_time: app.creation_time.timestamp_millis(),
        });
        rpc::Application {
            metadata,
            spec,
            status,
        }
    }
}

impl From<ApplicationState> for rpc::ApplicationState {
    fn from(s: ApplicationState) -> Self {
        match s {
            ApplicationState::Disabled => Self::Disabled,
            ApplicationState::Enabled => Self::Enabled,
        }
    }
}

impl From<ApplicationState> for i32 {
    fn from(s: ApplicationState) -> Self {
        s as i32
    }
}

impl From<SessionState> for rpc::SessionState {
    fn from(state: SessionState) -> Self {
        match state {
            SessionState::Open => rpc::SessionState::Open,
            SessionState::Closed => rpc::SessionState::Closed,
            SessionState::Suspending => rpc::SessionState::Suspending,
            SessionState::Suspended => rpc::SessionState::Suspended,
        }
    }
}

impl From<SessionState> for i32 {
    fn from(s: SessionState) -> Self {
        s as i32
    }
}

impl From<TaskState> for rpc::TaskState {
    fn from(state: TaskState) -> Self {
        match state {
            TaskState::Pending => rpc::TaskState::Pending,
            TaskState::Running => rpc::TaskState::Running,
            TaskState::Succeed => rpc::TaskState::Succeed,
            TaskState::Failed => rpc::TaskState::Failed,
            TaskState::Cancelled => rpc::TaskState::Cancelled,
        }
    }
}

impl From<TaskState> for i32 {
    fn from(s: TaskState) -> Self {
        s as i32
    }
}

impl From<Shim> for rpc::Shim {
    fn from(s: Shim) -> Self {
        match s {
            Shim::Host => Self::Host,
            Shim::Wasm => Self::Wasm,
            Shim::Cri => Self::Cri,
        }
    }
}

impl From<Shim> for i32 {
    fn from(s: Shim) -> Self {
        s as i32
    }
}

impl From<ExecutorState> for rpc::ExecutorState {
    fn from(s: ExecutorState) -> Self {
        match s {
            ExecutorState::Void => rpc::ExecutorState::ExecutorVoid,
            ExecutorState::Idle => rpc::ExecutorState::ExecutorIdle,
            ExecutorState::Binding => rpc::ExecutorState::ExecutorBinding,
            ExecutorState::Bound => rpc::ExecutorState::ExecutorBound,
            ExecutorState::Unbinding => rpc::ExecutorState::ExecutorUnbinding,
            ExecutorState::Releasing => rpc::ExecutorState::ExecutorReleasing,
            ExecutorState::Released => rpc::ExecutorState::ExecutorReleased,
            _ => rpc::ExecutorState::ExecutorUnknown,
        }
    }
}

impl From<ExecutorState> for i32 {
    fn from(s: ExecutorState) -> Self {
        s as i32
    }
}

impl From<&Session> for EventScope {
    fn from(session: &Session) -> Self {
        Self::session(session.id.clone()).with_recoverable(session.recoverable)
    }
}

impl From<Session> for EventScope {
    fn from(session: Session) -> Self {
        Self::session(session.id).with_recoverable(session.recoverable)
    }
}

impl From<&Volume> for EventScope {
    fn from(volume: &Volume) -> Self {
        Self::volume(volume.id().to_owned())
    }
}

impl From<Volume> for EventScope {
    fn from(volume: Volume) -> Self {
        Self::volume(volume.id)
    }
}

impl From<&Task> for EventScope {
    fn from(task: &Task) -> Self {
        Self::session(task.ssn_id.clone()).with_subject(task.id)
    }
}

impl From<&TaskGID> for EventScope {
    fn from(gid: &TaskGID) -> Self {
        Self::session(gid.ssn_id.clone()).with_subject(gid.task_id)
    }
}

impl From<Task> for EventScope {
    fn from(task: Task) -> Self {
        Self::from(&task)
    }
}

impl From<TaskGID> for EventScope {
    fn from(gid: TaskGID) -> Self {
        Self::from(&gid)
    }
}

impl From<Paging> for rpc::Paging {
    fn from(info: Paging) -> Self {
        Self {
            limit: info.limit() as i32,
            number: info.number(),
            total: info.total(),
        }
    }
}

impl From<VolumeMount> for rpc::VolumeMount {
    fn from(mount: VolumeMount) -> Self {
        Self {
            source: mount.source,
            mount_path: mount.mount_path,
            read_only: mount.read_only,
        }
    }
}

impl From<&VolumeAttributes> for rpc::VolumeAttributes {
    fn from(attributes: &VolumeAttributes) -> Self {
        Self {
            name: attributes.name.clone(),
            driver: attributes.driver.clone(),
            parameters: attributes.parameters.clone(),
            capacity_bytes: attributes.capacity_bytes,
            read_only: attributes.read_only,
        }
    }
}

impl From<VolumeState> for rpc::VolumeState {
    fn from(state: VolumeState) -> Self {
        match state {
            VolumeState::Provisioning => Self::Provisioning,
            VolumeState::Ready => Self::Ready,
            VolumeState::Deleting => Self::Deleting,
            VolumeState::Failed => Self::Failed,
        }
    }
}

impl From<&Volume> for rpc::Volume {
    fn from(volume: &Volume) -> Self {
        Self {
            id: volume.id.clone(),
            attributes: Some((&volume.attributes).into()),
            state: rpc::VolumeState::from(volume.state) as i32,
            driver_name: volume.driver_name.clone(),
            volume_handle: volume.volume_handle.clone(),
            volume_context: volume.volume_context.clone(),
            capacity_bytes: volume.capacity_bytes,
            events: volume
                .events
                .iter()
                .cloned()
                .map(rpc::Event::from)
                .collect(),
        }
    }
}
