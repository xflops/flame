"""AsyncIO frontend client and task watches."""

import asyncio
from datetime import datetime, timezone
from typing import Any, AsyncIterator, Dict, Iterable, List, Optional, Union
from urllib.parse import urlparse

import grpc

from flamepy.core.aio.volume import Volume, _name
from flamepy.core.types import (
    Application,
    ApplicationAttributes,
    ApplicationFilter,
    ApplicationSchema,
    ApplicationState,
    Event,
    ExecutorFilter,
    FlameClientTls,
    FlameError,
    FlameErrorCode,
    NodeFilter,
    Page,
    Paging,
    SessionAttributes,
    SessionFilter,
    SessionID,
    SessionState,
    Shim,
    Task,
    TaskFilter,
    TaskID,
    TaskOptions,
    TaskState,
    VolumeAttributes,
    VolumeFilter,
    VolumeMount,
    VolumeState,
    _normalize_volume_mounts,
    short_name,
)
from flamepy.proto.frontend_pb2 import (
    CloseSessionRequest,
    CreateSessionRequest,
    CreateTaskRequest,
    CreateVolumeRequest,
    DeleteSessionRequest,
    DeleteVolumeRequest,
    GetApplicationRequest,
    GetSessionRequest,
    GetTaskRequest,
    GetVolumeRequest,
    ListApplicationsRequest,
    ListExecutorsRequest,
    ListNodesRequest,
    ListSessionsRequest,
    ListTasksRequest,
    ListVolumesRequest,
    OpenSessionRequest,
    RegisterApplicationRequest,
    ResumeSessionRequest,
    SuspendSessionRequest,
    UnregisterApplicationRequest,
    WatchTaskRequest,
)
from flamepy.proto.frontend_pb2_grpc import FrontendStub
from flamepy.proto.types_pb2 import (
    ApplicationSchema as ApplicationSchemaProto,
)
from flamepy.proto.types_pb2 import (
    ApplicationSpec,
    Environment,
    SessionSpec,
    TaskSpec,
)
from flamepy.proto.types_pb2 import (
    Paging as PagingProto,
)
from flamepy.proto.types_pb2 import (
    ResourceRequirement as ResourceRequirementProto,
)
from flamepy.proto.types_pb2 import VolumeAttributes as VolumeAttributesProto
from flamepy.proto.types_pb2 import (
    VolumeMount as VolumeMountProto,
)


def _page(response: Any, items: List[Any]) -> Page[Any]:
    if not response.HasField("paging"):
        raise FlameError(FlameErrorCode.INTERNAL, "list response is missing paging")
    wire = response.paging
    paging = Paging(limit=wire.limit, number=wire.number, total=wire.total if wire.HasField("total") else None)
    if paging.total is None or not 1 <= paging.limit <= 1000 or paging.number < 1:
        raise FlameError(FlameErrorCode.INTERNAL, "invalid list response paging or missing total")
    return Page(items=items, paging=paging)


def _wire_paging(paging: Optional[Paging]) -> Optional[PagingProto]:
    return None if paging is None else PagingProto(limit=paging.limit, number=paging.number, total=paging.total)


def _optional_field(message: Any, field: str) -> Any:
    return getattr(message, field) if message.HasField(field) else None


def _events_from_proto(events) -> List[Event]:
    return [Event(event.code, event.message, datetime.fromtimestamp(event.creation_time / 1000, tz=timezone.utc)) for event in events]


def _application_from_proto(app) -> Application:
    spec = app.spec
    schema = None
    if spec.HasField("schema"):
        schema = ApplicationSchema(
            input=_optional_field(spec.schema, "input"),
            output=_optional_field(spec.schema, "output"),
            common_data=_optional_field(spec.schema, "common_data"),
        )
    return Application(
        id=app.metadata.id,
        name=app.metadata.name,
        state=ApplicationState(app.status.state),
        creation_time=datetime.fromtimestamp(app.status.creation_time / 1000, tz=timezone.utc),
        shim=Shim(spec.shim),
        image=_optional_field(spec, "image"),
        description=_optional_field(spec, "description"),
        labels=list(spec.labels),
        command=_optional_field(spec, "command"),
        arguments=list(spec.arguments),
        environments={env.name: env.value for env in spec.environments},
        working_directory=_optional_field(spec, "working_directory"),
        max_instances=_optional_field(spec, "max_instances"),
        delay_release=_optional_field(spec, "delay_release"),
        schema=schema,
        url=_optional_field(spec, "url"),
        installer=_optional_field(spec, "installer"),
    )


def _session_from_proto(connection: "Connection", response) -> "Session":
    return Session(
        connection=connection,
        id=response.metadata.id,
        application=response.spec.application,
        recoverable=response.spec.recoverable if response.spec.HasField("recoverable") else True,
        state=SessionState(response.status.state),
        creation_time=datetime.fromtimestamp(response.status.creation_time / 1000, tz=timezone.utc),
        pending=response.status.pending,
        running=response.status.running,
        succeed=response.status.succeed,
        failed=response.status.failed,
        completion_time=(datetime.fromtimestamp(response.status.completion_time / 1000, tz=timezone.utc) if response.status.HasField("completion_time") else None),
        common_data=_optional_field(response.spec, "common_data"),
        events=_events_from_proto(response.status.events),
        volumes={name: VolumeMount(mount_path=mount.mount_path, read_only=mount.read_only, source=_optional_field(mount, "source")) for name, mount in response.spec.volumes.items()},
    )


def _volume_from_proto(response) -> Volume:
    attrs = response.attributes
    return Volume(
        name=attrs.name,
        id=response.id,
        attributes=VolumeAttributes(name=attrs.name, driver=attrs.driver, parameters=dict(attrs.parameters), capacity_bytes=_optional_field(attrs, "capacity_bytes"), read_only=attrs.read_only),
        state=VolumeState(response.state),
        capacity_bytes=_optional_field(response, "capacity_bytes"),
        driver_name=_optional_field(response, "driver_name"),
        volume_handle=_optional_field(response, "volume_handle"),
        volume_context=dict(response.volume_context),
        read_only=attrs.read_only,
        events=_events_from_proto(response.events),
    )


def _task_from_proto(response, session_id: str) -> Task:
    return Task(
        id=response.metadata.id,
        session_id=session_id,
        state=TaskState(response.status.state),
        creation_time=datetime.fromtimestamp(response.status.creation_time / 1000, tz=timezone.utc),
        input=_optional_field(response.spec, "input"),
        output=_optional_field(response.spec, "output"),
        affinity=set(response.spec.affinity),
        completion_time=(datetime.fromtimestamp(response.status.completion_time / 1000, tz=timezone.utc) if response.status.HasField("completion_time") else None),
        events=_events_from_proto(response.status.events),
    )


def _raise_for_result(response, operation: str) -> None:
    if response.return_code != 0:
        raise FlameError(FlameErrorCode.INTERNAL, response.message or f"{operation} failed with return_code {response.return_code}")


def _grpc_error(error: grpc.RpcError, operation: str) -> FlameError:
    return _grpc_status_error(error.code(), error.details(), operation)


def _grpc_status_error(code: grpc.StatusCode, details: str, operation: str) -> FlameError:
    """Preserve server errors even when a streamed page has no initial metadata."""
    mapping = {
        grpc.StatusCode.NOT_FOUND: FlameErrorCode.NOT_FOUND,
        grpc.StatusCode.ALREADY_EXISTS: FlameErrorCode.ALREADY_EXISTS,
        grpc.StatusCode.INVALID_ARGUMENT: FlameErrorCode.INVALID_ARGUMENT,
        grpc.StatusCode.FAILED_PRECONDITION: FlameErrorCode.INVALID_STATE,
    }
    return FlameError(mapping.get(code, FlameErrorCode.INTERNAL), f"{operation}: {details or ''}")


def _verify_recovery(response, recoverable: bool) -> None:
    if not recoverable and (not response.spec.HasField("recoverable") or response.spec.recoverable):
        raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "server did not confirm non-recoverable session support")


def _session_spec(attrs: SessionAttributes) -> SessionSpec:
    if attrs.common_data is not None and not isinstance(attrs.common_data, bytes):
        raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "common_data must be bytes in core API")
    spec = SessionSpec(
        application=attrs.application,
        recoverable=attrs.recoverable,
        common_data=attrs.common_data,
        tokens=attrs.tokens,
        volumes={name: VolumeMountProto(mount_path=mount.mount_path, read_only=mount.read_only, source=mount.source) for name, mount in _normalize_volume_mounts(attrs.volumes).items()},
        min_instances=attrs.min_instances,
        max_instances=attrs.max_instances,
        batch_size=attrs.batch_size,
    )
    if attrs.resreq is not None:
        spec.resreq.CopyFrom(ResourceRequirementProto(cpu=attrs.resreq.cpu, memory=attrs.resreq.memory, gpu=attrs.resreq.gpu))
    return spec


async def connect(addr: str, tls_config: Optional[FlameClientTls] = None) -> "Connection":
    return await Connection.connect(addr, tls_config)


async def _volume_operation(method: str, *args):
    from flamepy.core.types import FlameContext

    context = FlameContext()
    async with await connect(context.endpoint, context.tls) as connection:
        return await getattr(connection, method)(*args)


async def create_volume(attributes: VolumeAttributes) -> Volume:
    return await _volume_operation("create_volume", attributes)


async def get_volume(name: str) -> Volume:
    return await _volume_operation("get_volume", name)


async def list_volumes(filter: Optional[VolumeFilter] = None) -> Page[Volume]:
    return await _volume_operation("list_volumes", filter)


async def delete_volume(name: str) -> None:
    return await _volume_operation("delete_volume", name)


class Connection:
    """One frontend gRPC channel owned by the event loop that created it."""

    def __init__(self, addr: str, channel: grpc.aio.Channel, frontend: FrontendStub):
        self.addr = addr
        self._channel = channel
        self._frontend = frontend
        self._loop = asyncio.get_running_loop()
        self._closed = False
        self._submissions: set[asyncio.Task] = set()
        self._watches: set[asyncio.Task] = set()
        self._results: set[asyncio.Future] = set()
        self._session_watches: Dict[SessionID, _SessionWatch] = {}

    @classmethod
    async def connect(cls, addr: str, tls_config: Optional[FlameClientTls] = None) -> "Connection":
        if not addr:
            raise FlameError(FlameErrorCode.INVALID_CONFIG, "address cannot be empty")
        channel = None
        try:
            parsed = urlparse(addr)
            host = parsed.hostname or parsed.path
            port = parsed.port or 8080
            target = f"{host}:{port}"
            if parsed.scheme == "https":
                from flamepy.core.tls import channel_credentials

                channel = grpc.aio.secure_channel(target, channel_credentials(tls_config))
            else:
                channel = grpc.aio.insecure_channel(target)
            await asyncio.wait_for(channel.channel_ready(), timeout=10)
            return cls(addr, channel, FrontendStub(channel))
        except BaseException as error:
            if channel is not None:
                await channel.close()
            if isinstance(error, asyncio.CancelledError):
                raise
            if isinstance(error, FlameError):
                raise
            if isinstance(error, asyncio.TimeoutError):
                raise FlameError(FlameErrorCode.INVALID_CONFIG, f"timeout connecting to {addr}") from error
            raise FlameError(FlameErrorCode.INVALID_CONFIG, f"failed to connect to {addr}: {error}") from error

    def _check_loop(self) -> None:
        if asyncio.get_running_loop() is not self._loop:
            raise RuntimeError("aio Flame connection used from another event loop")
        if self._closed:
            raise RuntimeError("Flame connection is closed")

    async def __aenter__(self) -> "Connection":
        self._check_loop()
        return self

    async def __aexit__(self, *_exc) -> None:
        await self.close()

    async def close(self) -> None:
        if asyncio.get_running_loop() is not self._loop:
            raise RuntimeError("aio Flame connection used from another event loop")
        if self._closed:
            return
        self._closed = True
        for session_watch in tuple(self._session_watches.values()):
            session_watch.close(FlameError(FlameErrorCode.INTERNAL, "connection closed during task watch"))
        watches = list(self._watches)
        for watch in watches:
            watch.cancel()
        if watches:
            await asyncio.gather(*watches, return_exceptions=True)
        for result in tuple(self._results):
            if not result.done():
                result.set_exception(FlameError(FlameErrorCode.INTERNAL, "connection closed during task watch"))
        await self._channel.close()
        if self._submissions:
            await asyncio.gather(*tuple(self._submissions), return_exceptions=True)

    async def _rpc(self, method: str, request, operation: str):
        self._check_loop()
        try:
            return await getattr(self._frontend, method)(request)
        except grpc.RpcError as error:
            raise _grpc_error(error, operation) from error

    async def create_volume(self, attributes: VolumeAttributes) -> Volume:
        """Accept provisioning; check the returned state before using the volume."""
        wire = VolumeAttributesProto(name=_name(attributes.name), driver=attributes.driver, parameters=attributes.parameters, capacity_bytes=attributes.capacity_bytes, read_only=attributes.read_only)
        return _volume_from_proto(await self._rpc("CreateVolume", CreateVolumeRequest(attributes=wire), "failed to create volume"))

    async def get_volume(self, name: str) -> Volume:
        return _volume_from_proto(await self._rpc("GetVolume", GetVolumeRequest(name=_name(name)), "failed to get volume"))

    async def list_volumes(self, filter: Optional[VolumeFilter] = None) -> Page[Volume]:
        filter = filter or VolumeFilter()
        response = await self._rpc("ListVolumes", ListVolumesRequest(names=[_name(name) for name in filter.names], paging=_wire_paging(filter.paging)), "failed to list volumes")
        return _page(response, [_volume_from_proto(volume) for volume in response.volumes])

    async def delete_volume(self, name: str) -> None:
        response = await self._rpc("DeleteVolume", DeleteVolumeRequest(name=_name(name)), "failed to delete volume")
        _raise_for_result(response, "delete volume")

    async def register_application(self, name: str, app_attrs: Union[ApplicationAttributes, Dict[str, Any]]) -> None:
        if isinstance(app_attrs, dict):
            app_attrs = ApplicationAttributes(**app_attrs)
        schema = None
        if app_attrs.schema is not None:
            values = {field: getattr(app_attrs.schema, field) for field in ("input", "output", "common_data") if getattr(app_attrs.schema, field) and getattr(app_attrs.schema, field).strip()}
            if values:
                schema = ApplicationSchemaProto(**values)
        spec = ApplicationSpec(
            shim=(app_attrs.shim or Shim.HOST).value,
            image=app_attrs.image,
            command=app_attrs.command,
            description=app_attrs.description,
            labels=app_attrs.labels or [],
            arguments=app_attrs.arguments or [],
            environments=[Environment(name=k, value=v) for k, v in (app_attrs.environments or {}).items()],
            working_directory=app_attrs.working_directory,
            max_instances=app_attrs.max_instances,
            delay_release=app_attrs.delay_release,
            schema=schema,
            url=app_attrs.url,
            installer=app_attrs.installer,
        )
        response = await self._rpc("RegisterApplication", RegisterApplicationRequest(name=name, application=spec), "failed to register application")
        _raise_for_result(response, "register application")

    async def unregister_application(self, name: str) -> None:
        response = await self._rpc("UnregisterApplication", UnregisterApplicationRequest(name=name), "failed to unregister application")
        _raise_for_result(response, "unregister application")

    async def list_applications(self, filter: Optional[ApplicationFilter] = None) -> Page[Application]:
        """List application metadata using reusable exact filters and paging."""
        filter = filter or ApplicationFilter()
        response = await self._rpc("ListApplications", ListApplicationsRequest(names=list(filter.names), state=int(filter.state) if filter.state is not None else None, paging=_wire_paging(filter.paging)), "failed to list applications")
        return _page(response, [_application_from_proto(app) for app in response.applications])

    async def get_application(self, name: str) -> Optional[Application]:
        try:
            response = await self._rpc("GetApplication", GetApplicationRequest(name=name), "failed to get application")
        except FlameError as error:
            if error.code == FlameErrorCode.NOT_FOUND:
                return None
            raise
        return _application_from_proto(response)

    async def list_executors(self, filter: Optional[ExecutorFilter] = None) -> Page[Any]:
        """List executor metadata using reusable assignment filters and paging."""
        filter = filter or ExecutorFilter()
        response = await self._rpc("ListExecutors", ListExecutorsRequest(ids=list(filter.ids), node=filter.node, application=filter.application, session_id=filter.session_id, state=int(filter.state) if filter.state is not None else None, paging=_wire_paging(filter.paging)), "failed to list executors")
        return _page(response, list(response.executors))

    async def list_nodes(self, filter: Optional[NodeFilter] = None) -> Page[Any]:
        """List node metadata using reusable exact filters and paging."""
        filter = filter or NodeFilter()
        response = await self._rpc("ListNodes", ListNodesRequest(names=list(filter.names), state=int(filter.state) if filter.state is not None else None, paging=_wire_paging(filter.paging)), "failed to list nodes")
        return _page(response, list(response.nodes))

    async def list_tasks(self, session_id: SessionID, filter: Optional[TaskFilter] = None) -> Page[Task]:
        """Read task metadata directly without an authoritative session read."""
        filter = filter or TaskFilter()
        response = await self._rpc("ListTasks", ListTasksRequest(session_id=session_id, ids=list(filter.ids), states=[int(state) for state in filter.states], paging=_wire_paging(filter.paging)), "failed to list tasks")
        return _page(response, [_task_from_proto(task, session_id) for task in response.tasks])

    async def create_session(self, attrs: SessionAttributes) -> "Session":
        response = await self._rpc("CreateSession", CreateSessionRequest(session_id=attrs.id or short_name(attrs.application), session=_session_spec(attrs)), "failed to create session")
        _verify_recovery(response, attrs.recoverable)
        return _session_from_proto(self, response)

    async def list_sessions(self, filter: Optional[SessionFilter] = None, *, state: Optional[SessionState] = None, ids: Optional[Iterable[SessionID]] = None, application: Optional[str] = None) -> Page["Session"]:
        """List session metadata. Existing exact-filter keywords override the filter."""
        filter = filter or SessionFilter()
        request = ListSessionsRequest(
            state=int(state if state is not None else filter.state) if state is not None or filter.state is not None else None, ids=list(ids) if ids is not None else list(filter.ids), application=application if application is not None else filter.application, paging=_wire_paging(filter.paging)
        )
        response = await self._rpc("ListSessions", request, "failed to list sessions")
        return _page(response, [_session_from_proto(self, item) for item in response.sessions])

    async def open_session(self, session_id: SessionID, spec: Optional[SessionAttributes] = None) -> "Session":
        response = await self._rpc("OpenSession", OpenSessionRequest(session_id=session_id, session=_session_spec(spec) if spec is not None else None), "failed to open session")
        if spec is not None:
            _verify_recovery(response, spec.recoverable)
        return _session_from_proto(self, response)

    async def get_session(self, session_id: SessionID) -> "Session":
        response = await self._rpc("GetSession", GetSessionRequest(session_id=session_id), "failed to get session")
        return _session_from_proto(self, response)

    async def close_session(self, session_id: SessionID) -> "Session":
        response = await self._rpc("CloseSession", CloseSessionRequest(session_id=session_id), "failed to close session")
        session_watch = self._session_watches.get(session_id)
        if session_watch is not None:
            session_watch.close(FlameError(FlameErrorCode.INTERNAL, "session closed during task watch"))
        return _session_from_proto(self, response)

    async def delete_session(self, session_id: SessionID) -> "Session":
        response = await self._rpc("DeleteSession", DeleteSessionRequest(session_id=session_id), "failed to delete session")
        session_watch = self._session_watches.get(session_id)
        if session_watch is not None:
            session_watch.close(FlameError(FlameErrorCode.INTERNAL, "session deleted during task watch"))
        return _session_from_proto(self, response)

    async def suspend_session(self, session_id: SessionID) -> "Session":
        """Suspend an open session. Non-recoverable sessions discard all tasks when suspension completes."""
        response = await self._rpc("SuspendSession", SuspendSessionRequest(session_id=session_id), "failed to suspend session")
        return _session_from_proto(self, response)

    async def resume_session(self, session_id: SessionID) -> "Session":
        """Resume a suspended session or reset exhausted binding retries on an open session."""
        response = await self._rpc("ResumeSession", ResumeSessionRequest(session_id=session_id), "failed to resume session")
        return _session_from_proto(self, response)

    def _watch_task(self, session_id: SessionID, task_id: TaskID, timeout: Optional[float]) -> "TaskWatcher":
        self._check_loop()
        session_watch = self._session_watches.get(session_id)
        if session_watch is None:
            session_watch = _SessionWatch(self, session_id)
            self._session_watches[session_id] = session_watch
        return session_watch.register(task_id, timeout)


class Session:
    """A session handle using its connection's aio frontend channel."""

    def __init__(
        self,
        connection: Connection,
        id: SessionID,
        application: str,
        state: SessionState,
        creation_time: datetime,
        pending: int,
        running: int,
        succeed: int,
        failed: int,
        completion_time: Optional[datetime],
        common_data: Optional[bytes] = None,
        events: Optional[List[Event]] = None,
        volumes: Optional[Dict[str, VolumeMount]] = None,
        recoverable: bool = True,
    ):
        self.connection = connection
        self.id = id
        self.application = application
        self.recoverable = recoverable
        self.state = state
        self.creation_time = creation_time
        self.pending = pending
        self.running = running
        self.succeed = succeed
        self.failed = failed
        self.completion_time = completion_time
        self._common_data = common_data
        self.events = events or []
        self.volumes = _normalize_volume_mounts(volumes or {})

    def common_data(self) -> Optional[bytes]:
        return self._common_data

    async def _create_task_response(self, input_data: bytes, option: Optional[TaskOptions] = None):
        if not isinstance(input_data, bytes):
            raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "input_data must be bytes in core API")
        option = option or TaskOptions()
        response = await self.connection._rpc("CreateTask", CreateTaskRequest(task=TaskSpec(session_id=self.id, input=input_data, affinity=list(option.affinity))), "failed to create task")
        return response, option

    async def create_task(self, input_data: bytes, option: Optional[TaskOptions] = None) -> Task:
        response, option = await self._create_task_response(input_data, option)
        task = _task_from_proto(response, self.id)
        task.input = input_data
        if not task.affinity:
            task.affinity = set(option.affinity)
        return task

    async def get_task(self, task_id: TaskID) -> Task:
        response = await self.connection._rpc("GetTask", GetTaskRequest(task_id=task_id, session_id=self.id), "failed to get task")
        return _task_from_proto(response, self.id)

    async def list_tasks(self, filter: Optional[TaskFilter] = None) -> Page[Task]:
        """List task metadata; detailed getters and watches retain payload access."""
        return await self.connection.list_tasks(self.id, filter)

    def watch_task(self, task_id: TaskID, timeout: Optional[float] = None) -> "TaskWatcher":
        return self.connection._watch_task(self.id, task_id, timeout)

    def submit(self, input_data: bytes, option: Optional[TaskOptions] = None) -> asyncio.Task[bytes]:
        """Schedule a task and return an awaitable before CreateTask replies."""
        self.connection._check_loop()

        async def start() -> bytes:
            try:
                return await (await self._start_task(input_data, option))
            except asyncio.CancelledError:
                if self.connection._closed:
                    raise FlameError(FlameErrorCode.INTERNAL, "connection closed during task submission") from None
                raise
            except Exception as error:
                if self.connection._closed:
                    raise FlameError(FlameErrorCode.INTERNAL, "connection closed during task submission") from error
                raise

        task = asyncio.create_task(start())
        self.connection._submissions.add(task)
        task.add_done_callback(self.connection._submissions.discard)
        return task

    async def run(self, input_data: bytes, option: Optional[TaskOptions] = None) -> bytes:
        """Run a task and return its output when it completes."""
        return await (await self._start_task(input_data, option))

    async def _start_task(self, input_data: bytes, option: Optional[TaskOptions] = None, *, _defer_watch: bool = False, _before_result=None, _discard_result_slot=None) -> asyncio.Future:
        response, _ = await self._create_task_response(input_data, option)
        task_id = response.metadata.id
        watcher = None if _defer_watch else self.watch_task(task_id)
        result = asyncio.get_running_loop().create_future()
        self.connection._results.add(result)
        result.add_done_callback(self.connection._results.discard)

        async def finish(*, output: Optional[bytes] = None, error: Optional[Exception] = None) -> None:
            if result.done():
                return
            slot_owned = False
            if _before_result is not None:
                slot_owned = await _before_result()
            if result.done():
                if slot_owned and _discard_result_slot is not None:
                    _discard_result_slot()
                return
            if error is None:
                result.set_result(output)
            else:
                result.set_exception(error)

        async def consume() -> None:
            active_watcher = watcher
            try:
                if active_watcher is None:
                    # The synchronous facade can return as soon as CreateTask
                    # succeeds. WatchTask sends a current-status snapshot, so
                    # this one-turn delay cannot miss task completion.
                    await asyncio.sleep(0)
                    active_watcher = self.watch_task(task_id)
                async for update in active_watcher:
                    if update.is_cancelled():
                        await finish(error=FlameError(FlameErrorCode.INTERNAL, "Task was cancelled"))
                        return
                    if update.is_failed():
                        message = next((event.message for event in update.events or [] if event.code == TaskState.FAILED), "Task failed without error message")
                        await finish(error=FlameError(FlameErrorCode.INTERNAL, message))
                        return
                    if update.is_completed():
                        await finish(output=update.output)
                        return
                await finish(error=FlameError(FlameErrorCode.INTERNAL, "task watch closed before completion"))
            except asyncio.CancelledError:
                if not result.done():
                    result.set_exception(FlameError(FlameErrorCode.INTERNAL, "connection closed during task watch"))
                raise
            except Exception as exc:
                if self.connection._closed:
                    # Closing can win the race with starting the watch, which then
                    # fails because the connection is closed.
                    error = FlameError(FlameErrorCode.INTERNAL, "connection closed during task watch")
                elif isinstance(exc, FlameError):
                    error = exc
                else:
                    error = FlameError(FlameErrorCode.INTERNAL, f"Watch failed: {exc}")
                await finish(error=error)
            finally:
                if active_watcher is not None:
                    active_watcher.close()

        watch = asyncio.create_task(consume())
        self.connection._watches.add(watch)
        watch.add_done_callback(self.connection._watches.discard)

        def cancel_watch(future: asyncio.Future) -> None:
            if future.cancelled():
                watch.cancel()

        result.add_done_callback(cancel_watch)
        return result

    async def close(self) -> None:
        await self.connection.close_session(self.id)

    def _refresh(self, other: "Session") -> "Session":
        for name in ("state", "pending", "running", "succeed", "failed", "completion_time", "events"):
            setattr(self, name, getattr(other, name))
        return other

    async def suspend(self) -> "Session":
        """Suspend this session and refresh its local state from the response."""
        return self._refresh(await self.connection.suspend_session(self.id))

    async def resume(self) -> "Session":
        """Resume this session and refresh its local state from the response."""
        return self._refresh(await self.connection.resume_session(self.id))


class _SessionWatch:
    """One bidirectional WatchTasks stream shared by a session's subscribers."""

    def __init__(self, connection: Connection, session_id: SessionID):
        self._connection = connection
        self._session_id = session_id
        self._requests: asyncio.Queue[Optional[TaskID]] = asyncio.Queue()
        self._subscribers: Dict[TaskID, set[TaskWatcher]] = {}
        self._stream = None
        self._closed = False
        self._reader = asyncio.create_task(self._read())

    def register(self, task_id: TaskID, timeout: Optional[float]) -> "TaskWatcher":
        watcher = TaskWatcher(self, task_id, timeout)
        subscribers = self._subscribers.get(task_id)
        if subscribers is None:
            subscribers = set()
            self._subscribers[task_id] = subscribers
        subscribers.add(watcher)
        # Each registration asks the frontend for a current snapshot. Reusing
        # a locally cached status could return stale task metadata.
        self._requests.put_nowait(task_id)
        return watcher

    def unregister(self, watcher: "TaskWatcher") -> None:
        subscribers = self._subscribers.get(watcher._task_id)
        if subscribers is not None:
            subscribers.discard(watcher)

    async def _request_stream(self):
        while True:
            task_id = await self._requests.get()
            if task_id is None:
                return
            yield WatchTaskRequest(task_id=task_id, session_id=self._session_id)

    async def _read(self) -> None:
        error = FlameError(FlameErrorCode.INTERNAL, "task watch stream closed before completion")
        try:
            self._stream = self._connection._frontend.WatchTasks(self._request_stream())
            async for response in self._stream:
                task = _task_from_proto(response, self._session_id)
                subscribers = self._subscribers.get(task.id)
                if subscribers is None:
                    continue
                if task.is_completed() or task.is_failed():
                    self._subscribers.pop(task.id, None)
                for watcher in tuple(subscribers):
                    watcher._deliver(task)
        except asyncio.CancelledError:
            return
        except grpc.RpcError as exc:
            error = _grpc_error(exc, "failed to watch session tasks")
        except Exception as exc:
            error = FlameError(FlameErrorCode.INTERNAL, f"Watch failed: {exc}")
        finally:
            self.close(error)

    def close(self, error: FlameError) -> None:
        if self._closed:
            return
        self._closed = True
        if self._connection._session_watches.get(self._session_id) is self:
            self._connection._session_watches.pop(self._session_id)
        for subscribers in self._subscribers.values():
            for watcher in tuple(subscribers):
                watcher._fail(error)
        self._subscribers.clear()
        self._requests.put_nowait(None)
        if self._stream is not None:
            self._stream.cancel()
        if self._reader is not asyncio.current_task():
            self._reader.cancel()


_SESSION_DIAGNOSTIC_TIMEOUT = 1.0


class TaskWatcher(AsyncIterator[Task]):
    """A task's latest status followed by updates from its session stream."""

    def __init__(self, session_watch: _SessionWatch, task_id: TaskID, timeout: Optional[float] = None):
        self._session_watch = session_watch
        self._task_id = task_id
        self._updates: asyncio.Queue[Union[Task, FlameError, None]] = asyncio.Queue(maxsize=1)
        self._loop = asyncio.get_running_loop()
        self._timeout = timeout
        self._deadline = asyncio.get_running_loop().time() + timeout if timeout is not None else None
        self._closed = False

    def _put(self, update: Union[Task, FlameError, None]) -> None:
        if self._closed:
            return
        if self._updates.full():
            self._updates.get_nowait()
        self._updates.put_nowait(update)

    def _deliver(self, task: Task) -> None:
        self._put(task)

    def _fail(self, error: FlameError) -> None:
        self._put(error)

    def __aiter__(self) -> "TaskWatcher":
        return self

    async def __anext__(self) -> Task:
        if asyncio.get_running_loop() is not self._loop:
            raise RuntimeError("aio task watch used from another event loop")
        if self._closed:
            raise StopAsyncIteration
        try:
            if self._deadline is not None:
                remaining = self._deadline - asyncio.get_running_loop().time()
                if remaining <= 0:
                    raise asyncio.TimeoutError
                update = await asyncio.wait_for(self._updates.get(), remaining)
            else:
                update = await self._updates.get()
            if update is None:
                raise StopAsyncIteration
            if isinstance(update, FlameError):
                self.close()
                raise update
            if update.is_completed() or update.is_failed():
                self.close()
            return update
        except asyncio.TimeoutError as error:
            self.close()
            message = f"watch_task timed out after {self._timeout} seconds"
            # Fetch diagnostics only on failure. A bounded best-effort read must
            # not hide the original timeout if the manager is unreachable.
            try:
                session = await asyncio.wait_for(
                    self._session_watch._connection.get_session(self._session_watch._session_id),
                    _SESSION_DIAGNOSTIC_TIMEOUT,
                )
                events = "; ".join(f"[{event.code}] {event.message}" for event in session.events if event.message)
                if events:
                    message += f"; session {session.id!r} events: {events}"
            except Exception:
                pass
            raise TimeoutError(message) from error

    def close(self) -> None:
        if asyncio.get_running_loop() is not self._loop:
            raise RuntimeError("aio task watch used from another event loop")
        if not self._closed:
            # Wake a reader already waiting in Queue.get(), including the
            # synchronous facade's blocked next() call.
            self._put(None)
            self._closed = True
            self._session_watch.unregister(self)
