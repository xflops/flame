"""Tests for flamepy.agent Session APIs."""

import asyncio
import importlib
import json
import threading
from concurrent.futures import Future
from dataclasses import FrozenInstanceError
from unittest.mock import patch

import pytest

from flamepy import FlameError, FlameErrorCode, ResourceRequirement
from flamepy.agent import CommandResult, Sandbox, Session, open_session
from flamepy.agent.sandbox import _decode_result, _encode_request
from flamepy.agent.session import _encode_options, _SessionOptions
from flamepy.core import TaskFuture
from flamepy.core import client as core_client
from flamepy.core.types import SessionAttributes


class FakeSession:
    def __init__(self, session_id="ssn-1", application="flmbox", common_data=None, recoverable=True):
        self.id = session_id
        self.application = application
        self.recoverable = recoverable
        self._common_data = common_data
        self.closed = False
        self.invoked = []
        self.invoke_result = json.dumps({"exit_code": 0, "stdout": list(b"ok\n"), "stderr": []}).encode("utf-8")

    def common_data(self):
        return self._common_data

    def run(self, payload):
        self.invoked.append(("run", payload))
        return self.invoke_result

    def _start_task(self, payload, *, decoder):
        self.invoked.append(("submit", payload))
        future = Future()
        future.set_result(decoder(self.invoke_result))
        return future

    def close(self):
        self.closed = True


def create_from_options(application, common_data=None, **kwargs):
    return FakeSession(common_data=common_data)


@pytest.mark.parametrize("recoverable", [False, True])
@pytest.mark.parametrize("existing", [False, True])
def test_recovery_mode_exposes_effective_core_value(recoverable, existing):
    core = FakeSession(common_data=_encode_options(_SessionOptions(image="python:3.12-slim")), recoverable=recoverable)
    with patch("flamepy.agent.session._create_core_session", return_value=core), patch("flamepy.agent.session._open_core_session", return_value=core):
        session = open_session(ssn_id="ssn-1", recoverable=not recoverable) if existing else open_session(image="python:3.12-slim", recoverable=recoverable)
    assert session.recoverable is recoverable
    with pytest.raises(AttributeError):
        session.recoverable = not recoverable
    session.close()
    with pytest.raises(FlameError) as error:
        _ = session.recoverable
    assert error.value.code == FlameErrorCode.INVALID_STATE


def test_agent_public_exports():
    import flamepy.agent as agent

    assert agent.__all__ == [
        "CommandResult",
        "Sandbox",
        "Session",
        "open_session",
    ]
    assert agent.Session is Session
    assert agent.open_session is open_session
    assert not hasattr(agent, "create_session")
    assert not hasattr(agent, "close_session")
    assert not hasattr(agent, "SessionAttr")
    assert not hasattr(agent, "ResourceRequirement")
    assert not hasattr(agent, "FlameError")
    assert not hasattr(agent, "Script")
    assert not hasattr(agent, "flmexec")
    assert not hasattr(agent, "SessionOutput")

    with pytest.raises(ModuleNotFoundError):
        importlib.import_module("flamepy.tools")


def test_private_session_options_are_frozen():
    options = _SessionOptions(image="a")
    with pytest.raises(FrozenInstanceError):
        options.image = "b"


@pytest.mark.parametrize("recovery_option, expected", [({}, False), ({"recoverable": False}, False), ({"recoverable": True}, True)])
def test_open_without_id_creates_normalized_session(recovery_option, expected):
    created = {}

    def fake_create_session(application, common_data=None, min_instances=0, max_instances=None, resreq=None, recoverable=True):
        created["recoverable"] = recoverable
        created["application"] = application
        created["common_data"] = common_data
        created["min_instances"] = min_instances
        created["max_instances"] = max_instances
        created["resreq"] = resreq
        return FakeSession(common_data=common_data, recoverable=recoverable)

    with patch("flamepy.agent.session._create_core_session", fake_create_session):
        agent_session = open_session(image="python:3.12-slim", min_instances=1, **recovery_option)

    assert created["recoverable"] is expected
    assert agent_session.recoverable is expected
    assert created["application"] == "flmbox"
    assert created["max_instances"] is None
    assert created["min_instances"] == 1
    assert agent_session.attr.image == "python:3.12-slim"
    assert agent_session.id == "ssn-1"
    stored = json.loads(created["common_data"].decode("utf-8"))
    assert "language" not in stored
    assert "runtime" not in stored
    assert stored["min_instances"] == 1
    assert stored["resreq"] is None


def test_open_stores_image_for_flmbox_and_restores_it():
    created = {}

    def fake_create_session(application, common_data=None, **kwargs):
        created["common_data"] = common_data
        return FakeSession(common_data=common_data)

    with patch("flamepy.agent.session._create_core_session", fake_create_session):
        agent_session = open_session(image="python:3.12-slim")

    assert agent_session.attr.image == "python:3.12-slim"
    # flmbox reads the sandbox image from the session common_data "image" key.
    assert json.loads(created["common_data"].decode("utf-8"))["image"] == "python:3.12-slim"

    reopened = FakeSession(common_data=created["common_data"])
    with patch("flamepy.agent.session._open_core_session", return_value=reopened):
        assert open_session(ssn_id="ssn-1").attr.image == "python:3.12-slim"


def test_open_requires_image_before_creating_session():
    with patch("flamepy.agent.session._create_core_session") as create:
        with pytest.raises(FlameError, match="image") as exc:
            open_session()
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT
    create.assert_not_called()


def test_open_missing_id_requires_image_before_creating_session():
    missing = FlameError(FlameErrorCode.NOT_FOUND, "session not found")
    with patch("flamepy.agent.session._open_core_session", side_effect=missing) as core_open:
        with pytest.raises(FlameError, match="image") as exc:
            open_session(ssn_id="named")
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT
    core_open.assert_called_once_with("named")


@pytest.mark.parametrize("image", [None, "", "  ", 5])
def test_open_rejects_invalid_image(image):
    with pytest.raises(FlameError, match="image") as exc:
        open_session(image=image)
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT


def test_run_code_rejects_unsupported_language():
    with patch("flamepy.agent.session._create_core_session", create_from_options):
        agent_session = open_session(image="python:3.12-slim")
        for call in (agent_session.run_code, agent_session.submit_code):
            with pytest.raises(FlameError) as exc:
                call("1", language="javascript")
            assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT
    assert agent_session._session.invoked == []


def test_open_copies_resreq():
    resreq = ResourceRequirement(cpu=2, memory=1024, gpu=1)
    created = {}

    def fake_create_session(application, common_data=None, resreq=None, **kwargs):
        created["resreq"] = resreq
        return FakeSession(common_data=common_data)

    with patch("flamepy.agent.session._create_core_session", fake_create_session):
        agent_session = open_session(image="python:3.12-slim", resreq=resreq)

    resreq.cpu = 99
    assert agent_session.attr.resreq.cpu == 2
    assert created["resreq"].cpu == 2
    assert created["resreq"] is not resreq


def test_run_code_encodes_flmbox_request():
    with patch("flamepy.agent.session._create_core_session", create_from_options):
        agent_session = open_session(image="python:3.12-slim")
        result = agent_session.run_code("echo hello", input=b"in")

    assert result == CommandResult(exit_code=0, stdout=b"ok\n", stderr=b"")
    kind, payload = agent_session._session.invoked[0]
    assert kind == "run"
    request = json.loads(payload.decode("utf-8"))
    assert request == {"code": "echo hello", "language": "shell", "cwd": None, "envs": None, "input": [105, 110], "timeout": None}


def test_run_and_submit_code_pass_per_call_options_to_flmbox():
    with patch("flamepy.agent.session._create_core_session", create_from_options):
        agent_session = open_session(image="python:3.12-slim")
        agent_session.run_code("echo hi", cwd="/tmp", envs={"A": "1"}, timeout=5)
        agent_session.submit_code("print(1)", language="python", cwd="/work", timeout=2.5).result()

    run_request = json.loads(agent_session._session.invoked[0][1].decode("utf-8"))
    assert run_request == {"code": "echo hi", "language": "shell", "cwd": "/tmp", "envs": {"A": "1"}, "input": None, "timeout": 5}
    submit_request = json.loads(agent_session._session.invoked[1][1].decode("utf-8"))
    assert submit_request["language"] == "python"
    assert submit_request["cwd"] == "/work"
    assert submit_request["timeout"] == 2.5


def test_run_code_without_input():
    with patch("flamepy.agent.session._create_core_session", create_from_options):
        agent_session = open_session(image="python:3.12-slim")
        agent_session.run_code("print(1)")

    request = json.loads(agent_session._session.invoked[0][1].decode("utf-8"))
    assert request["language"] == "shell"
    assert request["input"] is None


def test_run_code_returns_a_failing_script_as_a_result():
    core_session = FakeSession()
    core_session.invoke_result = json.dumps({"exit_code": 3, "stdout": list(b"partial"), "stderr": list(b"boom")}).encode("utf-8")
    with patch("flamepy.agent.session._create_core_session", return_value=core_session):
        result = open_session(image="python:3.12-slim").run_code("raise SystemExit(3)")

    assert result.exit_code == 3
    assert not result.ok
    assert result.stdout_text() == "partial"
    assert result.stderr_text() == "boom"


def test_run_code_rejects_non_bytes_input():
    with patch("flamepy.agent.session._create_core_session", create_from_options):
        agent_session = open_session(image="python:3.12-slim")
        with pytest.raises(FlameError) as exc:
            agent_session.run_code("print(1)", input="not-bytes")
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT


def test_submit_code_decodes_future():
    with patch("flamepy.agent.session._create_core_session", create_from_options):
        agent_session = open_session(image="python:3.12-slim")
        future = agent_session.submit_code("print(1)")

    result = future.result()
    assert isinstance(result, CommandResult)
    assert result.stdout_text() == "ok\n"
    assert agent_session._session.invoked[0][0] == "submit"


@pytest.mark.parametrize("facade", ["session", "sandbox"])
def test_command_callback_can_call_sync_sdk(frontend_server, facade):
    endpoint, service, server_loop = frontend_server
    connection = core_client.connect(endpoint)
    service.task_output = FakeSession().invoke_result
    service.create_task_gate = asyncio.Event()
    callback_result = Future()
    try:
        core_session = connection.create_session(SessionAttributes(application="flmbox"))
        agent = Sandbox(core_session) if facade == "sandbox" else Session(core_session, _SessionOptions())

        def follow_up(done):
            try:
                callback_result.set_result((done.result().stdout_text(), core_session.get_task("task-1").id))
            except Exception as error:
                callback_result.set_exception(error)

        command = agent.submit_code("echo ok")
        command.add_done_callback(follow_up)
        server_loop.loop.call_soon_threadsafe(service.create_task_gate.set)
        assert callback_result.result(timeout=3) == ("ok\n", "task-1")
    finally:
        connection.close()


def test_submit_code_completion_is_not_blocked_by_user_callbacks(frontend_server):
    endpoint, service, _ = frontend_server
    service.task_output = FakeSession().invoke_result
    connection = core_client.connect(endpoint)
    core_session = connection.create_session(SessionAttributes(application="flmbox"))
    release_callbacks = threading.Event()
    all_callbacks_started = threading.Event()
    started = 0
    started_lock = threading.Lock()

    def blocked_callback(_):
        nonlocal started
        with started_lock:
            started += 1
            if started == 4:
                all_callbacks_started.set()
        release_callbacks.wait(timeout=5)

    try:
        for _ in range(4):
            future = TaskFuture(connection)
            future.add_done_callback(blocked_callback)
            future.set_result(b"done")
        assert all_callbacks_started.wait(timeout=2)

        agent_session = Session(core_session, _SessionOptions())
        mapped = agent_session.submit_code("print(1)")
        assert mapped.result(timeout=2).stdout_text() == "ok\n"
    finally:
        release_callbacks.set()
        connection.close()


def test_open_restores_legacy_options_without_image():
    session = FakeSession(session_id="ssn-open", common_data=b'{"image": null, "min_instances": 1}')

    with patch("flamepy.agent.session._open_core_session", return_value=session):
        agent_session = open_session(ssn_id="ssn-open")

    assert agent_session.id == "ssn-open"
    assert agent_session.attr.image is None
    assert agent_session.attr.min_instances == 1


def test_open_missing_id_passes_creation_options_only_after_not_found():
    calls = []

    def fake_open(session_id, attrs=None):
        calls.append((session_id, attrs))
        if attrs is None:
            raise FlameError(FlameErrorCode.NOT_FOUND, "session not found")
        return FakeSession(session_id=session_id, common_data=attrs.common_data)

    resreq = ResourceRequirement(cpu=1)
    with patch("flamepy.agent.session._open_core_session", fake_open):
        agent_session = open_session(ssn_id="named", image="img", min_instances=1, max_instances=2, resreq=resreq)

    assert calls[0] == ("named", None)
    session_id, attrs = calls[1]
    assert session_id == "named"
    assert attrs.id == "named"
    assert attrs.application == "flmbox"
    assert attrs.min_instances == 1
    assert attrs.max_instances == 2
    assert attrs.resreq == resreq
    assert json.loads(attrs.common_data.decode("utf-8"))["image"] == "img"
    assert agent_session.id == "named"
    assert agent_session.attr.image == "img"


def test_open_existing_session_keeps_its_own_options():
    options = _SessionOptions(image="img", min_instances=2, max_instances=3, resreq=ResourceRequirement(cpu=4))
    existing = FakeSession(common_data=_encode_options(options))

    with patch("flamepy.agent.session._open_core_session", return_value=existing) as core_open:
        agent_session = open_session(ssn_id="ssn-1", image="ignored")

    core_open.assert_called_once_with("ssn-1")
    assert agent_session.attr == options


@pytest.mark.parametrize("code", [FlameErrorCode.INTERNAL, FlameErrorCode.INVALID_STATE, FlameErrorCode.INVALID_CONFIG])
def test_open_does_not_try_creation_after_other_errors(code):
    error = FlameError(code, "cannot open session")
    with patch("flamepy.agent.session._open_core_session", side_effect=error) as core_open:
        with pytest.raises(FlameError) as exc:
            open_session(ssn_id="named")
    assert exc.value is error
    core_open.assert_called_once_with("named")


def test_open_rejects_non_flmbox_session():
    session = FakeSession(application="flmping")

    with patch("flamepy.agent.session._open_core_session", return_value=session):
        with pytest.raises(FlameError) as exc:
            open_session(ssn_id="other")
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT


def test_open_rejects_invalid_common_data():
    session = FakeSession(common_data=b"not-json")

    with patch("flamepy.agent.session._open_core_session", return_value=session):
        with pytest.raises(FlameError) as exc:
            open_session(ssn_id="ssn-1")
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT


def test_open_rejects_invalid_input_type():
    with pytest.raises(FlameError) as exc:
        open_session(ssn_id=123)
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT


def test_close_destroys_session_and_is_idempotent():
    core_session = FakeSession()

    with patch("flamepy.agent.session._create_core_session", return_value=core_session):
        agent_session = open_session(image="python:3.12-slim")
        agent_session.close()
        agent_session.close()

    assert core_session.closed is True
    with pytest.raises(FlameError) as exc:
        agent_session.run_code("print(1)")
    assert exc.value.code == FlameErrorCode.INVALID_STATE


def test_close_can_retry_after_rpc_failure():
    core_session = FakeSession()
    agent_session = Session(core_session, _SessionOptions())
    error = FlameError(FlameErrorCode.INTERNAL, "response lost")
    with patch.object(core_session, "close", side_effect=[error, None]) as core_close:
        with pytest.raises(FlameError) as exc:
            agent_session.close()
        assert exc.value is error
        assert agent_session.id == core_session.id
        agent_session.close()
        agent_session.close()
    assert core_close.call_count == 2
    with pytest.raises(FlameError) as exc:
        agent_session.run_code("echo done")
    assert exc.value.code == FlameErrorCode.INVALID_STATE


def test_context_manager_closes_session():
    core_session = FakeSession()

    with patch("flamepy.agent.session._create_core_session", return_value=core_session):
        with open_session(image="python:3.12-slim") as agent_session:
            assert agent_session.id == "ssn-1"
        with pytest.raises(FlameError) as exc:
            agent_session.run_code("print(1)")
    assert core_session.closed is True
    assert exc.value.code == FlameErrorCode.INVALID_STATE


def test_decode_result_rejects_invalid_output():
    with pytest.raises(FlameError) as exc:
        _decode_result(b"not-json")
    assert exc.value.code == FlameErrorCode.INTERNAL


def test_encode_request_matches_flmbox_contract():
    payload = json.loads(_encode_request("print(1)", "python", None, None, None, None).decode("utf-8"))
    assert payload == {"code": "print(1)", "language": "python", "cwd": None, "envs": None, "input": None, "timeout": None}

    payload = json.loads(_encode_request("echo ok", "shell", None, None, b"ab", None).decode("utf-8"))
    assert payload["input"] == [97, 98]


@pytest.mark.parametrize("recoverable", [False, True])
def test_attach_preserves_stored_recovery_mode_by_default(recoverable):
    core = FakeSession(common_data=_encode_options(_SessionOptions(image="python:3.12-slim")), recoverable=recoverable)
    with patch("flamepy.agent.session._open_core_session", return_value=core) as core_open:
        session = open_session(ssn_id="ssn-1")
    core_open.assert_called_once_with("ssn-1")
    assert session.recoverable is recoverable


@pytest.mark.parametrize("recovery_option, expected", [({}, False), ({"recoverable": True}, True)])
def test_named_creation_forwards_recovery_mode(recovery_option, expected):
    core = FakeSession(common_data=_encode_options(_SessionOptions(image="python:3.12-slim")), recoverable=expected)
    missing = FlameError(FlameErrorCode.NOT_FOUND, "session not found")
    with patch("flamepy.agent.session._open_core_session", side_effect=[missing, core]) as core_open:
        session = open_session(ssn_id="ssn-1", image="python:3.12-slim", **recovery_option)
    assert core_open.call_args.args[1].recoverable is expected
    assert session.recoverable is expected
