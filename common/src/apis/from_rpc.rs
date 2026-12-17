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

use chrono::{DateTime, Duration, Utc};

use rpc::flame::v1 as rpc;

use super::types::*;
use super::{
    normalize_volume_mounts, normalize_volume_name, validate_volume_name, VolumeAttributes,
    VolumeMount, VolumeState,
};
use crate::FlameError;

impl From<rpc::RegisterNodeResult> for RegisterNodeResult {
    fn from(result: rpc::RegisterNodeResult) -> Self {
        match result {
            rpc::RegisterNodeResult::Ok => Self::Ok,
            rpc::RegisterNodeResult::InventoryMismatch => Self::InventoryMismatch,
        }
    }
}

impl TryFrom<i32> for RegisterNodeResult {
    type Error = FlameError;

    fn try_from(code: i32) -> Result<Self, Self::Error> {
        rpc::RegisterNodeResult::try_from(code)
            .map(Into::into)
            .map_err(|_| {
                FlameError::InvalidState(format!("unknown node registration result code: {code}"))
            })
    }
}

impl TryFrom<rpc::VolumeAttributes> for VolumeAttributes {
    type Error = FlameError;

    fn try_from(attributes: rpc::VolumeAttributes) -> Result<Self, Self::Error> {
        let name = normalize_volume_name(&attributes.name)?;
        if !attributes.driver.is_empty() {
            validate_volume_name(&attributes.driver)?;
        }
        if attributes.capacity_bytes == Some(0) {
            return Err(FlameError::InvalidConfig(
                "volume capacity must be positive".into(),
            ));
        }
        Ok(Self {
            name,
            driver: attributes.driver,
            parameters: attributes.parameters,
            capacity_bytes: attributes.capacity_bytes,
            read_only: attributes.read_only,
        })
    }
}

impl TryFrom<rpc::Volume> for super::Volume {
    type Error = FlameError;

    fn try_from(volume: rpc::Volume) -> Result<Self, Self::Error> {
        let attributes = volume
            .attributes
            .ok_or_else(|| FlameError::InvalidConfig("volume metadata requires attributes".into()))?
            .try_into()?;
        let record = Self {
            id: volume.id,
            attributes,
            parameters: std::collections::HashMap::new(),
            state: volume.state.try_into()?,
            driver_name: volume.driver_name,
            volume_handle: volume.volume_handle,
            volume_context: volume.volume_context,
            capacity_bytes: volume.capacity_bytes,
            events: volume.events.into_iter().map(Into::into).collect(),
        };
        record.validate()?;
        Ok(record)
    }
}

impl TryFrom<i32> for VolumeState {
    type Error = FlameError;

    fn try_from(state: i32) -> Result<Self, Self::Error> {
        match rpc::VolumeState::try_from(state) {
            Ok(rpc::VolumeState::Provisioning) => Ok(Self::Provisioning),
            Ok(rpc::VolumeState::Ready) => Ok(Self::Ready),
            Ok(rpc::VolumeState::Deleting) => Ok(Self::Deleting),
            Ok(rpc::VolumeState::Failed) => Ok(Self::Failed),
            Err(_) => Err(FlameError::InvalidConfig("invalid volume state".into())),
        }
    }
}

impl From<rpc::ResourceRequirement> for ResourceRequirement {
    fn from(req: rpc::ResourceRequirement) -> Self {
        Self {
            cpu: req.cpu,
            memory: req.memory,
            gpu: req.gpu,
        }
    }
}

impl From<rpc::NodeInfo> for NodeInfo {
    fn from(info: rpc::NodeInfo) -> Self {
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

impl From<rpc::NodeNetworkInterface> for NodeNetworkInterface {
    fn from(info: rpc::NodeNetworkInterface) -> Self {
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

impl From<rpc::NodePciDevice> for NodePciDevice {
    fn from(info: rpc::NodePciDevice) -> Self {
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

impl From<rpc::NodeState> for NodeState {
    fn from(state: rpc::NodeState) -> Self {
        match state {
            rpc::NodeState::Unknown => NodeState::Unknown,
            rpc::NodeState::Ready => NodeState::Ready,
            rpc::NodeState::NotReady => NodeState::NotReady,
        }
    }
}

impl From<i32> for NodeState {
    fn from(state: i32) -> Self {
        match state {
            0 => NodeState::Unknown,
            1 => NodeState::Ready,
            2 => NodeState::NotReady,
            _ => NodeState::Unknown,
        }
    }
}

impl From<rpc::Node> for Node {
    fn from(node: rpc::Node) -> Self {
        let status = node.status.unwrap_or_default();
        let metadata = node.metadata.unwrap_or_default();
        let spec = node.spec.unwrap_or_default();
        Self {
            name: metadata.name,
            creation_time: Default::default(),
            capacity: status.capacity.unwrap_or_default().into(),
            allocatable: status.allocatable.unwrap_or_default().into(),
            info: status.info.unwrap_or_default().into(),
            state: status.state.into(),
            shims: spec
                .shims
                .into_iter()
                .filter_map(|shim| Shim::try_from(shim).ok())
                .collect(),
        }
    }
}

impl From<rpc::Event> for Event {
    fn from(event: rpc::Event) -> Self {
        Self {
            code: event.code,
            message: event.message,
            creation_time: DateTime::from_timestamp_millis(event.creation_time).unwrap_or_default(),
        }
    }
}

impl From<rpc::Result> for FlameResult {
    fn from(result: rpc::Result) -> Self {
        Self {
            return_code: result.return_code,
            message: result.message,
        }
    }
}

impl TryFrom<rpc::Task> for TaskContext {
    type Error = FlameError;

    fn try_from(task: rpc::Task) -> Result<Self, Self::Error> {
        let metadata = task
            .metadata
            .ok_or(FlameError::InvalidConfig("metadata".to_string()))?;

        let spec = task
            .spec
            .ok_or(FlameError::InvalidConfig("spec".to_string()))?;

        Ok(TaskContext {
            task_id: metadata.id.clone(),
            session_id: spec.session_id.to_string(),
            input: spec.input.map(TaskInput::from),
        })
    }
}

impl TryFrom<rpc::Application> for ApplicationContext {
    type Error = FlameError;

    fn try_from(app: rpc::Application) -> Result<Self, Self::Error> {
        let metadata = app
            .metadata
            .ok_or(FlameError::InvalidConfig("metadata".to_string()))?;

        let spec = app
            .spec
            .ok_or(FlameError::InvalidConfig("spec".to_string()))?;

        Ok(ApplicationContext {
            name: metadata.name.clone(),
            shim: Shim::from(spec.shim()),
            image: spec.image.clone(),
            command: spec.command.clone(),
            arguments: spec.arguments.clone(),
            working_directory: spec.working_directory.clone(),
            environments: spec
                .environments
                .clone()
                .into_iter()
                .map(|e| (e.name, e.value))
                .collect(),
            url: spec.url.clone(),
            installer: spec.installer.clone(),
        })
    }
}

impl TryFrom<(rpc::Application, rpc::Session)> for SessionContext {
    type Error = FlameError;
    fn try_from((app, ssn): (rpc::Application, rpc::Session)) -> Result<Self, Self::Error> {
        let metadata = ssn
            .metadata
            .ok_or(FlameError::InvalidConfig("metadata".to_string()))?;

        let spec = ssn
            .spec
            .ok_or(FlameError::InvalidConfig("spec".to_string()))?;

        let application = ApplicationContext::try_from(app)?;

        Ok(SessionContext {
            session_id: metadata.id,
            application,
            common_data: spec.common_data.map(CommonData::from),
            tokens: spec.tokens,
            volumes: normalize_volume_mounts(
                spec.volumes
                    .into_iter()
                    .map(|(name, mount)| (name, mount.into()))
                    .collect(),
            )?,
            batch_size: spec.batch_size,
        })
    }
}

impl From<rpc::ApplicationSchema> for ApplicationSchema {
    fn from(schema: rpc::ApplicationSchema) -> Self {
        Self {
            input: schema.input,
            output: schema.output,
            common_data: schema.common_data,
        }
    }
}

impl TryFrom<rpc::Application> for Application {
    type Error = FlameError;
    fn try_from(app: rpc::Application) -> Result<Self, Self::Error> {
        Application::try_from(&app)
    }
}

impl TryFrom<&rpc::Application> for Application {
    type Error = FlameError;
    fn try_from(app: &rpc::Application) -> Result<Self, Self::Error> {
        let metadata = app.metadata.clone().ok_or(FlameError::InvalidConfig(
            "application metadata is empty".to_string(),
        ))?;

        let spec = app.spec.clone().ok_or(FlameError::InvalidConfig(
            "application spec is empty".to_string(),
        ))?;

        let status = app.status.ok_or(FlameError::InvalidConfig(
            "application status is empty".to_string(),
        ))?;

        Ok(Application {
            name: metadata.name.clone(),
            version: 0,
            state: ApplicationState::from(status.state()),
            creation_time: DateTime::<Utc>::from_timestamp_millis(status.creation_time).ok_or(
                FlameError::InvalidState("invalid creation time".to_string()),
            )?,
            shim: Shim::from(spec.shim()),
            image: spec.image.clone(),
            description: spec.description.clone(),
            labels: spec.labels.clone(),
            command: spec.command.clone(),
            arguments: spec.arguments.to_vec(),
            environments: spec
                .environments
                .clone()
                .into_iter()
                .map(|e| (e.name, e.value))
                .collect(),
            working_directory: spec.working_directory,
            max_instances: spec.max_instances.unwrap_or(DEFAULT_MAX_INSTANCES),
            delay_release: spec
                .delay_release
                .map(Duration::seconds)
                .unwrap_or(DEFAULT_DELAY_RELEASE),
            schema: spec.schema.map(ApplicationSchema::from),
            url: spec.url.clone(),
            installer: spec.installer.clone(),
        })
    }
}

impl From<rpc::ApplicationSpec> for ApplicationAttributes {
    fn from(spec: rpc::ApplicationSpec) -> Self {
        Self {
            shim: Shim::from(spec.shim()),
            image: spec.image.clone(),
            description: spec.description.clone(),
            labels: spec.labels.clone(),
            command: spec.command.clone(),
            arguments: spec.arguments.clone(),
            environments: spec
                .environments
                .clone()
                .into_iter()
                .map(|e| (e.name, e.value))
                .collect(),
            working_directory: spec.working_directory.clone().filter(|wd| !wd.is_empty()),
            max_instances: spec.max_instances.unwrap_or(DEFAULT_MAX_INSTANCES),
            delay_release: spec
                .delay_release
                .map(Duration::seconds)
                .unwrap_or(DEFAULT_DELAY_RELEASE),
            schema: spec.schema.map(ApplicationSchema::from),
            url: spec.url.clone(),
            installer: spec.installer.clone(),
        }
    }
}

impl From<rpc::ApplicationState> for ApplicationState {
    fn from(s: rpc::ApplicationState) -> Self {
        match s {
            rpc::ApplicationState::Disabled => Self::Disabled,
            rpc::ApplicationState::Enabled => Self::Enabled,
        }
    }
}

impl TryFrom<i32> for ApplicationState {
    type Error = FlameError;
    fn try_from(s: i32) -> Result<Self, Self::Error> {
        let state = rpc::ApplicationState::try_from(s)
            .map_err(|_| FlameError::InvalidState("unknown application state".to_string()))?;
        Ok(Self::from(state))
    }
}

impl From<rpc::SessionState> for SessionState {
    fn from(s: rpc::SessionState) -> Self {
        match s {
            rpc::SessionState::Open => SessionState::Open,
            rpc::SessionState::Closed => SessionState::Closed,
            rpc::SessionState::Suspending => SessionState::Suspending,
            rpc::SessionState::Suspended => SessionState::Suspended,
        }
    }
}

impl TryFrom<i32> for SessionState {
    type Error = FlameError;
    fn try_from(s: i32) -> Result<Self, Self::Error> {
        let state = rpc::SessionState::try_from(s)
            .map_err(|_| FlameError::InvalidState("invalid session state".to_string()))?;
        Ok(Self::from(state))
    }
}

impl From<rpc::TaskState> for TaskState {
    fn from(s: rpc::TaskState) -> Self {
        match s {
            rpc::TaskState::Pending => TaskState::Pending,
            rpc::TaskState::Running => TaskState::Running,
            rpc::TaskState::Succeed => TaskState::Succeed,
            rpc::TaskState::Failed => TaskState::Failed,
            rpc::TaskState::Cancelled => TaskState::Cancelled,
        }
    }
}

impl TryFrom<i32> for TaskState {
    type Error = FlameError;
    fn try_from(s: i32) -> Result<Self, Self::Error> {
        let state = rpc::TaskState::try_from(s)
            .map_err(|_| FlameError::InvalidState("invalid task state".to_string()))?;
        Ok(Self::from(state))
    }
}

impl TryFrom<String> for Shim {
    type Error = FlameError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        match s.to_lowercase().as_str() {
            "host" => Ok(Self::Host),
            "wasm" => Ok(Self::Wasm),
            "cri" => Ok(Self::Cri),
            _ => Err(FlameError::InvalidConfig(format!("invalid shim: {s}"))),
        }
    }
}

impl From<rpc::Shim> for Shim {
    fn from(s: rpc::Shim) -> Self {
        match s {
            rpc::Shim::Host => Self::Host,
            rpc::Shim::Wasm => Self::Wasm,
            rpc::Shim::Cri => Self::Cri,
        }
    }
}

impl TryFrom<i32> for Shim {
    type Error = FlameError;

    fn try_from(v: i32) -> Result<Self, Self::Error> {
        let s = rpc::Shim::try_from(v)
            .map_err(|_| FlameError::InvalidState("invalid shim".to_string()))?;
        Ok(Self::from(s))
    }
}

impl From<rpc::ExecutorState> for ExecutorState {
    fn from(s: rpc::ExecutorState) -> Self {
        match s {
            rpc::ExecutorState::ExecutorVoid => ExecutorState::Void,
            rpc::ExecutorState::ExecutorIdle => ExecutorState::Idle,
            rpc::ExecutorState::ExecutorBinding => ExecutorState::Binding,
            rpc::ExecutorState::ExecutorBound => ExecutorState::Bound,
            rpc::ExecutorState::ExecutorUnbinding => ExecutorState::Unbinding,
            rpc::ExecutorState::ExecutorReleasing => ExecutorState::Releasing,
            rpc::ExecutorState::ExecutorReleased => ExecutorState::Released,
            _ => ExecutorState::Unknown,
        }
    }
}

impl From<i32> for ExecutorState {
    fn from(s: i32) -> Self {
        match s {
            1 => ExecutorState::Void,
            2 => ExecutorState::Idle,
            3 => ExecutorState::Binding,
            4 => ExecutorState::Bound,
            5 => ExecutorState::Unbinding,
            6 => ExecutorState::Releasing,
            7 => ExecutorState::Released,
            _ => ExecutorState::Unknown,
        }
    }
}

impl From<rpc::TaskResult> for TaskResult {
    fn from(result: rpc::TaskResult) -> Self {
        let state = if result.return_code != 0 {
            TaskState::Failed
        } else {
            TaskState::Succeed
        };

        Self {
            state,
            output: result.output.map(TaskOutput::from),
            message: result.message,
        }
    }
}

impl TryFrom<TaskResult> for rpc::TaskResult {
    type Error = FlameError;

    fn try_from(result: TaskResult) -> Result<Self, Self::Error> {
        let return_code = match result.state {
            TaskState::Failed => -1,
            TaskState::Succeed => 0,
            _ => {
                return Err(FlameError::InvalidState(format!(
                    "invalid task state: {:?}",
                    result.state
                )))
            }
        };

        Ok(Self {
            return_code,
            output: result.output.map(TaskOutput::into),
            message: result.message,
        })
    }
}

impl TryFrom<rpc::Paging> for Paging {
    type Error = FlameError;
    fn try_from(info: rpc::Paging) -> Result<Self, Self::Error> {
        let paging = Self::new()
            .with_limit(info.limit)?
            .with_number(info.number)?;
        Ok(match info.total {
            Some(total) => paging.with_total(total),
            None => paging,
        })
    }
}

impl TryFrom<Option<rpc::Paging>> for Paging {
    type Error = FlameError;
    fn try_from(info: Option<rpc::Paging>) -> Result<Self, Self::Error> {
        info.map(Self::try_from)
            .transpose()
            .map(Option::unwrap_or_default)
    }
}

impl From<rpc::VolumeMount> for VolumeMount {
    fn from(mount: rpc::VolumeMount) -> Self {
        Self {
            source: mount.source,
            mount_path: mount.mount_path,
            read_only: mount.read_only,
        }
    }
}

#[cfg(test)]
mod volume_mount_tests {
    use super::*;
    use std::collections::HashMap;

    fn context(mounts: HashMap<String, VolumeMount>) -> Result<SessionContext, FlameError> {
        let session = Session {
            id: "SessionCase".into(),
            volumes: mounts,
            ..Default::default()
        };
        let application = rpc::Application {
            metadata: Some(Default::default()),
            spec: Some(Default::default()),
            ..Default::default()
        };
        SessionContext::try_from((application, rpc::Session::from(&session)))
    }

    #[test]
    fn published_mount_source_survives_rpc_round_trip() {
        let mount = VolumeMount {
            source: Some("/var/flame/volumes/host/targets/executor/data".into()),
            mount_path: "/workspace".into(),
            read_only: true,
        };
        let wire: rpc::VolumeMount = mount.clone().into();
        assert_eq!(wire.source, mount.source);
        assert_eq!(VolumeMount::from(wire), mount);
    }

    #[test]
    fn inbound_session_context_normalizes_names_and_rejects_collisions() {
        let mount = VolumeMount {
            source: None,
            mount_path: "/CaseSensitive/Workspace".into(),
            read_only: true,
        };
        let decoded = context(HashMap::from([("WorkSpace".into(), mount.clone())])).unwrap();
        assert_eq!(decoded.session_id, "SessionCase");
        assert_eq!(
            decoded.volumes,
            HashMap::from([("workspace".into(), mount.clone())])
        );
        assert!(matches!(
            context(HashMap::from([
                ("WorkSpace".into(), mount.clone()),
                ("workspace".into(), mount)
            ])),
            Err(FlameError::InvalidConfig(_))
        ));
    }
}

#[cfg(test)]
mod volume_rpc_tests {
    use super::*;
    use crate::apis::Volume;

    fn attributes() -> rpc::VolumeAttributes {
        rpc::VolumeAttributes {
            name: "WorkSpace".into(),
            driver: "DriverAlias".into(),
            parameters: std::collections::HashMap::from([(
                "server".into(),
                "CaseSensitiveServer".into(),
            )]),
            capacity_bytes: Some(4096),
            read_only: true,
        }
    }

    #[test]
    fn volume_attribute_decoding_normalizes_only_name_and_validates_request() {
        let decoded = VolumeAttributes::try_from(attributes()).unwrap();
        assert_eq!(decoded.name, "workspace");
        assert_eq!(decoded.driver, "DriverAlias");
        assert_eq!(decoded.parameters["server"], "CaseSensitiveServer");
        assert_eq!(decoded.capacity_bytes, Some(4096));
        assert!(decoded.read_only);
        for invalid in [
            rpc::VolumeAttributes {
                name: "../bad".into(),
                ..attributes()
            },
            rpc::VolumeAttributes {
                driver: "../invalid".into(),
                ..attributes()
            },
            rpc::VolumeAttributes {
                capacity_bytes: Some(0),
                ..attributes()
            },
        ] {
            assert!(VolumeAttributes::try_from(invalid).is_err());
        }
    }

    #[test]
    fn creation_allows_omitted_driver_but_stored_volume_requires_resolution() {
        let mut request = attributes();
        request.driver.clear();
        let decoded = VolumeAttributes::try_from(request).unwrap();
        assert!(decoded.driver.is_empty());
        let unresolved = Volume::new(decoded);
        assert!(Volume::try_from(rpc::Volume::from(&unresolved)).is_err());
    }

    #[test]
    fn csi_parameter_snapshot_is_persisted_but_not_part_of_the_public_rpc() {
        let mut volume = Volume::new(VolumeAttributes::try_from(attributes()).unwrap());
        volume.attributes.parameters.clear();
        volume.parameters = std::collections::HashMap::from([
            ("server".into(), "PrivateServer".into()),
            ("share".into(), "/private/export".into()),
        ]);
        let persisted = serde_json::to_value(&volume).unwrap();
        assert_eq!(persisted["parameters"]["server"], "PrivateServer");
        assert_eq!(
            serde_json::from_value::<Volume>(persisted.clone())
                .unwrap()
                .parameters,
            volume.parameters
        );

        let wire = rpc::Volume::from(&volume);
        assert!(wire.attributes.as_ref().unwrap().parameters.is_empty());
        let decoded = Volume::try_from(wire).unwrap();
        assert!(decoded.parameters.is_empty());
        assert!(decoded.attributes.parameters.is_empty());

        let mut without_snapshot = persisted;
        without_snapshot
            .as_object_mut()
            .unwrap()
            .remove("parameters");
        assert!(serde_json::from_value::<Volume>(without_snapshot)
            .unwrap()
            .parameters
            .is_empty());
    }

    #[test]
    fn volume_wire_view_preserves_backend_state_events_and_rejects_unknown_states() {
        let mut volume = Volume::new(VolumeAttributes::try_from(attributes()).unwrap());
        volume.driver_name = Some("nfs.csi.k8s.io".into());
        volume.volume_handle = Some("opaque-CSI-Handle".into());
        volume.volume_context =
            std::collections::HashMap::from([("share".into(), "/CaseSensitive".into())]);
        volume.capacity_bytes = Some(8192);
        volume.events.push(Event {
            code: 42,
            message: Some("retrying".into()),
            creation_time: Utc::now(),
        });
        for state in [
            VolumeState::Provisioning,
            VolumeState::Ready,
            VolumeState::Deleting,
            VolumeState::Failed,
        ] {
            volume.state = state;
            let encoded = rpc::Volume::from(&volume);
            assert_eq!(VolumeState::try_from(encoded.state).unwrap(), state);
            assert_eq!(encoded.id, volume.id);
            assert_eq!(
                encoded.attributes.unwrap(),
                rpc::VolumeAttributes::from(&volume.attributes)
            );
            assert_eq!(encoded.driver_name, volume.driver_name);
            assert_eq!(encoded.volume_handle, volume.volume_handle);
            assert_eq!(encoded.volume_context, volume.volume_context);
            assert_eq!(encoded.capacity_bytes, Some(8192));
            assert_eq!(encoded.events.len(), 1);
            assert_eq!(encoded.events[0].code, 42);
        }
        for invalid in [-1, 4, i32::MAX] {
            assert!(VolumeState::try_from(invalid).is_err());
        }
    }
}
