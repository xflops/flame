"""Wire and core SDK volume schema compatibility."""

from flamepy import SessionAttributes, VolumeMount
from flamepy.core.aio.client import _session_from_proto, _session_spec
from flamepy.core.service import ApplicationContext, SessionContext
from flamepy.proto import shim_pb2, types_pb2, volume_pb2


def test_session_volume_maps_encode_and_restore_named_mounts():
    mount = VolumeMount(mount_path="/data", read_only=True)
    spec = _session_spec(SessionAttributes(application="app", volumes={"datasets": mount}))
    assert spec.volumes["datasets"].mount_path == "/data"
    assert spec.volumes["datasets"].read_only
    response = types_pb2.Session(metadata=types_pb2.Metadata(id="s1"), spec=spec, status=types_pb2.SessionStatus(creation_time=1))
    session = _session_from_proto(None, response)
    assert session.volumes == {"datasets": mount}


def test_old_sessions_and_contexts_default_to_independent_empty_maps():
    first = SessionAttributes(application="app")
    second = SessionAttributes(application="app")
    first.volumes["work"] = VolumeMount("/work")
    assert not second.volumes
    assert not _session_spec(second).volumes
    context = SessionContext(_common_data=None, session_id="s1", application=ApplicationContext("app"))
    assert not context.volumes
    assert not shim_pb2.SessionContext.FromString(b"").volumes


def test_volume_fields_preserve_existing_positional_arguments():
    attrs = SessionAttributes("app", "s1", b"data", {"api": "secret"}, 2, 4, 3, None)
    assert (attrs.min_instances, attrs.max_instances, attrs.batch_size) == (2, 4, 3)
    assert not attrs.volumes
    context = SessionContext(b"data", "s1", ApplicationContext("app"), {"api": "secret"}, 3)
    assert context.batch_size == 3
    assert not context.volumes


def test_shared_file_header_wire_contract_for_both_directions():
    header = volume_pb2.VolumeFileHeader(volume_name="v", path="f", size=3, sha256=bytes([7]) * 32)
    expected = bytes([0x0A, 1, ord("v"), 0x12, 1, ord("f"), 0x18, 3, 0x22, 32]) + bytes([7]) * 32
    assert header.SerializeToString() == expected
    assert volume_pb2.PutFileRequest(header=header).SerializeToString() == volume_pb2.GetFileResponse(header=header).SerializeToString()
    assert list(header.DESCRIPTOR.fields_by_name) == ["volume_name", "path", "size", "sha256"]
    assert volume_pb2.DESCRIPTOR.services_by_name["VolumeService"].methods_by_name["PutFile"].output_type.full_name == "flame.v1.Result"


def test_volume_session_requests_forward_canonical_mount_maps():
    import asyncio
    from unittest.mock import AsyncMock

    from flamepy.core.aio.client import Connection

    async def exercise():
        connection = Connection("http://unused", None, None)
        response = types_pb2.Session(metadata=types_pb2.Metadata(id="Session-A"), spec=types_pb2.SessionSpec(application="app"), status=types_pb2.SessionStatus(creation_time=1))
        connection._rpc = AsyncMock(return_value=response)
        attrs = SessionAttributes("app", id="Session-A", volumes={"WorkSPACE": VolumeMount("/Mixed/Workspace", read_only=True)})
        for method, call in (
            ("CreateSession", lambda: connection.create_session(attrs)),
            ("OpenSession", lambda: connection.open_session("Session-A", attrs)),
        ):
            await call()
            actual_method, request, _ = connection._rpc.await_args.args
            assert actual_method == method
            assert request.session_id == "Session-A"
            assert list(request.session.volumes) == ["workspace"]
            assert request.session.volumes["workspace"].mount_path == "/Mixed/Workspace"
            assert request.session.volumes["workspace"].read_only
        assert connection._rpc.await_count == 2

    asyncio.run(exercise())


def test_volume_mount_models_canonicalize_names_without_mutating_callers():
    mount = VolumeMount("/Mixed/Case", read_only=True)
    original = {"WorkSPACE": mount}
    attrs = SessionAttributes("App-A", id="Session-A", volumes=original)
    context = SessionContext(None, "Session-A", ApplicationContext("App-A"), volumes=original)
    assert attrs.volumes == context.volumes == {"workspace": mount}
    assert original == {"WorkSPACE": mount}
    assert attrs.volumes is not original and context.volumes is not original
    assert attrs.id == context.session_id == "Session-A"
    assert attrs.application == context.application.name == "App-A"
    assert attrs.volumes["workspace"].mount_path == "/Mixed/Case"
    assert attrs.volumes["workspace"].read_only


def test_volume_mount_models_reject_names_colliding_after_ascii_normalization():
    import pytest

    from flamepy.core.types import FlameError, FlameErrorCode

    mounts = {"Workspace": VolumeMount("/one"), "workspace": VolumeMount("/two", read_only=True)}
    for make in (
        lambda: SessionAttributes("app", volumes=mounts),
        lambda: SessionContext(None, "s1", ApplicationContext("app"), volumes=mounts),
    ):
        with pytest.raises(FlameError, match="duplicate volume name") as error:
            make()
        assert error.value.code == FlameErrorCode.INVALID_ARGUMENT
    assert list(mounts) == ["Workspace", "workspace"]


def test_session_request_rechecks_names_after_caller_mutates_attributes():
    import pytest

    from flamepy.core.types import FlameError

    attrs = SessionAttributes("app")
    attrs.volumes["WorkSPACE"] = VolumeMount("/Work", read_only=True)
    encoded = _session_spec(attrs)
    assert list(encoded.volumes) == ["workspace"]
    assert list(attrs.volumes) == ["WorkSPACE"]
    attrs.volumes["workspace"] = VolumeMount("/other")
    with pytest.raises(FlameError, match="duplicate volume name"):
        _session_spec(attrs)


def test_session_response_canonicalizes_raw_proto_names_and_rejects_aliases():
    import pytest

    from flamepy.core.types import FlameError

    response = types_pb2.Session(
        metadata=types_pb2.Metadata(id="Session-A"),
        spec=types_pb2.SessionSpec(application="App-A", volumes={"WorkSPACE": types_pb2.VolumeMount(mount_path="/Mixed/Case", read_only=True)}),
        status=types_pb2.SessionStatus(creation_time=1),
    )
    decoded = _session_from_proto(None, response)
    assert decoded.volumes == {"workspace": VolumeMount("/Mixed/Case", read_only=True)}
    assert decoded.id == "Session-A"
    response.spec.volumes["workspace"].mount_path = "/other"
    with pytest.raises(FlameError, match="duplicate volume name"):
        _session_from_proto(None, response)


def test_service_context_decode_rejects_raw_proto_aliases_before_session_hook():
    import asyncio

    from flamepy.core.aio.service import FlameInstanceServicer, FlameService

    class Service(FlameService):
        def __init__(self):
            self.contexts = []

        async def on_session_enter(self, context):
            self.contexts.append(context)

        async def on_task_invoke(self, context):
            return None

        async def on_session_leave(self):
            pass

    async def exercise():
        service = Service()
        servicer = FlameInstanceServicer(service)
        request = shim_pb2.SessionContext(
            session_id="Session-A",
            application=shim_pb2.ApplicationContext(name="App-A"),
            volumes={"WorkSPACE": types_pb2.VolumeMount(mount_path="/Mixed/Case", read_only=True, source="/var/flame/published/data")},
        )
        try:
            response = await servicer.OnSessionEnter(request, None)
            assert response.result.return_code == 0
            assert service.contexts[0].volumes == {"workspace": VolumeMount("/Mixed/Case", read_only=True, source="/var/flame/published/data")}
            assert service.contexts[0].session_id == "Session-A"
            assert service.contexts[0].volumes["workspace"].source == "/var/flame/published/data"
            request.volumes["workspace"].mount_path = "/other"
            response = await servicer.OnSessionEnter(request, None)
            assert response.result.return_code != 0
            assert "duplicate volume name" in response.result.message
            assert len(service.contexts) == 1
        finally:
            await servicer.close()

    asyncio.run(exercise())


def test_duplicate_volume_aliases_are_rejected_before_rpc_after_mutation():
    import asyncio
    from unittest.mock import AsyncMock

    import pytest

    from flamepy.core.aio.client import Connection
    from flamepy.core.types import FlameError, FlameErrorCode

    async def exercise():
        connection = Connection("http://unused", None, None)
        connection._rpc = AsyncMock(side_effect=AssertionError("unexpected RPC"))
        attrs = SessionAttributes("app", volumes={"WorkSPACE": VolumeMount("/Work")})
        attrs.volumes["WORKSPACE"] = VolumeMount("/other")
        for call in (lambda: connection.create_session(attrs), lambda: connection.open_session("Session-A", attrs)):
            with pytest.raises(FlameError, match="duplicate volume name") as error:
                await call()
            assert error.value.code == FlameErrorCode.INVALID_ARGUMENT
        connection._rpc.assert_not_called()

    asyncio.run(exercise())


def test_node_reports_configured_driver_names_as_a_list():
    info = types_pb2.NodeInfo(volume_drivers=["nfs"])
    assert info.SerializeToString() == b"\x3a\x03nfs"
    assert list(types_pb2.NodeInfo.FromString(info.SerializeToString()).volume_drivers) == ["nfs"]


def test_mount_source_is_optional_and_preserves_positional_arguments():
    mount = VolumeMount("/workspace", True)
    assert mount.source is None
    wire = types_pb2.VolumeMount(mount_path=mount.mount_path, read_only=mount.read_only)
    assert not wire.HasField("source")
    wire.source = "/var/flame/published/workspace"
    assert types_pb2.VolumeMount.FromString(wire.SerializeToString()).source == wire.source
    assert "volume_sources" not in shim_pb2.SessionContext.DESCRIPTOR.fields_by_name


def test_volume_crud_wire_contract_and_lifecycle_metadata():
    import asyncio
    from unittest.mock import AsyncMock

    from flamepy import VolumeAttributes, VolumeFilter, VolumeState
    from flamepy.core.aio.client import Connection

    async def exercise():
        connection = Connection("http://unused", None, None)
        response = types_pb2.Volume(id="stable-id", attributes=types_pb2.VolumeAttributes(name="workspace", driver="nfs", read_only=True, parameters={"share": "/data"}), state=types_pb2.VOLUME_STATE_PROVISIONING)
        connection._rpc = AsyncMock(return_value=response)
        volume = await connection.create_volume(VolumeAttributes(name="WorkSPACE", driver="nfs", parameters={"share": "/data"}, capacity_bytes=123, read_only=True))
        method, request, _ = connection._rpc.await_args.args
        assert method == "CreateVolume"
        assert request.attributes.name == "workspace"
        assert request.attributes.driver == "nfs"
        assert request.attributes.capacity_bytes == 123
        assert request.attributes.read_only
        assert volume.id == "stable-id"
        assert volume.state == VolumeState.PROVISIONING
        assert volume.attributes.parameters == {"share": "/data"}
        assert (await connection.get_volume("WORKSPACE")).name == "workspace"
        assert connection._rpc.await_args.args[1].name == "workspace"
        connection._rpc.return_value = types_pb2.VolumeList(volumes=[response], paging=types_pb2.Paging(limit=20, number=1, total=1))
        page = await connection.list_volumes(VolumeFilter(names=["WORKSPACE"]))
        assert list(connection._rpc.await_args.args[1].names) == ["workspace"]
        assert page.items[0].id == "stable-id"
        assert page.paging.total == 1
        connection._rpc.return_value = types_pb2.Result(return_code=0)
        await connection.delete_volume("WORKSPACE")
        assert connection._rpc.await_args.args[0] == "DeleteVolume"
        assert connection._rpc.await_args.args[1].name == "workspace"

    asyncio.run(exercise())


def test_volume_driver_is_selected_by_fsm_when_omitted():
    import asyncio
    from unittest.mock import AsyncMock

    from flamepy import VolumeAttributes
    from flamepy.core.aio.client import Connection

    async def exercise():
        connection = Connection("http://unused", None, None)
        response = types_pb2.Volume(
            id="selected-volume",
            attributes=types_pb2.VolumeAttributes(
                name="media",
                driver="site-default",
            ),
            state=types_pb2.VOLUME_STATE_PROVISIONING,
        )
        connection._rpc = AsyncMock(return_value=response)
        volume = await connection.create_volume(VolumeAttributes(name="media", capacity_bytes=1024))
        _, request, _ = connection._rpc.await_args.args
        assert request.attributes.driver == ""
        assert not request.attributes.parameters
        assert volume.attributes.driver == "site-default"

    asyncio.run(exercise())
