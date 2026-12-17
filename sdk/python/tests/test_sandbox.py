"""Tests for flamepy.agent.Sandbox."""

import json
from concurrent.futures import Future
from types import SimpleNamespace
from unittest.mock import patch

import pytest

from flamepy import FlameError, FlameErrorCode, ResourceRequirement
from flamepy.agent import CommandResult, Sandbox
from flamepy.agent import sandbox as sandbox_mod
from flamepy.core.types import SessionState


def ok_output(exit_code=0, stdout=b"ok\n", stderr=b""):
    return json.dumps({"exit_code": exit_code, "stdout": list(stdout), "stderr": list(stderr)}).encode("utf-8")


class FakeSession:
    def __init__(self, session_id="sandbox-1", application="flmbox"):
        self.id = session_id
        self.application = application
        self.closed = False
        self.submitted = []
        self.result = ok_output()
        self.error = None

    def _start_task(self, payload, *, decoder):
        self.submitted.append(payload)
        future = Future()
        if self.error is not None:
            future.set_exception(self.error)
        else:
            future.set_result(decoder(self.result))
        return future

    def close(self):
        self.closed = True


class FakeCore:
    def __init__(self, session=None):
        self.session = session or FakeSession()
        self.state = SessionState.OPEN
        self.create_kwargs = None
        self.create_app = None
        self.opened = None
        self.suspended = 0
        self.resumed = 0
        # states returned by successive get_session calls once suspend/resume was requested
        self.after_suspend = [SessionState.SUSPENDING, SessionState.SUSPENDED]
        self.after_resume = [SessionState.SUSPENDED, SessionState.OPEN]
        self.queue = []
        self.get_calls = 0

    def create(self, application, **kwargs):
        self.create_app = application
        self.create_kwargs = kwargs
        return self.session

    def open(self, sid):
        self.opened = sid
        return self.session

    def get(self, sid):
        self.get_calls += 1
        if self.queue:
            self.state = self.queue.pop(0)
        return SimpleNamespace(id=sid, state=self.state)

    def suspend(self, sid):
        self.suspended += 1
        self.queue = list(self.after_suspend)

    def resume(self, sid):
        self.resumed += 1
        self.queue = list(self.after_resume)


@pytest.fixture
def core():
    fake = FakeCore()
    with (
        patch.object(sandbox_mod, "_create_core_session", fake.create),
        patch.object(sandbox_mod, "_open_core_session", fake.open),
        patch.object(sandbox_mod, "_get_core_session", fake.get),
        patch.object(sandbox_mod, "_suspend_core_session", fake.suspend),
        patch.object(sandbox_mod, "_resume_core_session", fake.resume),
    ):
        yield fake


def sent(core, index=0):
    return json.loads(core.session.submitted[index].decode("utf-8"))


def test_create_session_args(core):
    box = Sandbox.create(image="alpine:3")
    kw = core.create_kwargs
    assert core.create_app == "flmbox"
    assert json.loads(kw["common_data"].decode("utf-8")) == {"image": "alpine:3"}
    assert kw["min_instances"] == 1 and kw["max_instances"] == 1 and kw["batch_size"] == 1
    assert kw["resreq"] is None
    assert kw["recoverable"] is False
    assert kw["session_id"].startswith("sandbox-") and len(kw["session_id"]) == len("sandbox-") + 10
    assert box.id == "sandbox-1"


def test_create_keeps_resreq_out_of_common_data(core):
    resreq = ResourceRequirement(cpu=2, memory=1024, gpu=0)
    Sandbox.create(image="alpine:3", resreq=resreq)
    kw = core.create_kwargs
    assert json.loads(kw["common_data"].decode("utf-8")) == {"image": "alpine:3"}
    assert kw["resreq"].cpu == 2 and kw["resreq"] is not resreq
    resreq.cpu = 9
    assert kw["resreq"].cpu == 2


def test_create_uses_the_given_sandbox_id(core):
    Sandbox.create(sandbox_id="my-box", image="alpine:3")
    assert core.create_kwargs["session_id"] == "my-box"


@pytest.mark.parametrize("sandbox_id", ["", "   ", 5])
def test_create_rejects_bad_sandbox_id(core, sandbox_id):
    with pytest.raises(FlameError) as exc:
        Sandbox.create(sandbox_id=sandbox_id, image="alpine:3")
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT
    assert core.create_kwargs is None


def test_create_requires_image(core):
    with pytest.raises(TypeError, match="image"):
        Sandbox.create()
    assert core.create_kwargs is None


@pytest.mark.parametrize("image", [None, "", "  ", 5])
def test_create_rejects_bad_image(core, image):
    with pytest.raises(FlameError, match="image") as exc:
        Sandbox.create(image=image)
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT
    assert core.create_kwargs is None


def test_connect_checks_application(core):
    assert Sandbox.connect("sandbox-1").id == "sandbox-1"
    assert core.opened == "sandbox-1"
    core.session = FakeSession(application="flmexec")
    with pytest.raises(FlameError) as exc:
        Sandbox.connect("x")
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT


def test_run_request_and_result(core):
    box = Sandbox.create(image="alpine:3")
    core.session.result = ok_output(3, b"out\xff", b"err")
    result = box.run("ls", cwd="/tmp", envs={"A": "1"}, timeout=5)
    assert sent(core) == {"code": "ls", "language": "shell", "cwd": "/tmp", "envs": {"A": "1"}, "input": None, "timeout": 5}
    assert result == CommandResult(3, b"out\xff", b"err")
    assert not result.ok
    assert result.stdout_text() == "out�"
    assert result.stderr_text() == "err"


def test_run_defaults_and_zero_exit(core):
    box = Sandbox.create(image="alpine:3")
    result = box.run("true")
    assert sent(core) == {"code": "true", "language": "shell", "cwd": None, "envs": None, "input": None, "timeout": None}
    assert result.ok


def test_run_code_request_and_input(core):
    box = Sandbox.create(image="alpine:3")
    box.run_code("echo hi", language="shell", input=b"in", timeout=2.5)
    assert sent(core) == {"code": "echo hi", "language": "shell", "cwd": None, "envs": None, "input": [105, 110], "timeout": 2.5}
    box.run_code("print(1)")
    assert sent(core, 1) == {"code": "print(1)", "language": "python", "cwd": None, "envs": None, "input": None, "timeout": None}


def test_validation_errors(core):
    box = Sandbox.create(image="alpine:3")
    for call in (
        lambda: box.run_code("x", language="javascript"),
        lambda: box.run_code("x", input="str"),
        lambda: box.run("ls", timeout=0),
        lambda: box.run(""),
    ):
        with pytest.raises(FlameError) as exc:
            call()
        assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT
    assert core.session.submitted == []


def test_submit_futures(core):
    box = Sandbox.create(image="alpine:3")
    assert box.submit("ls").result() == CommandResult(0, b"ok\n", b"")
    assert box.submit_code("print(1)").result().stdout_text() == "ok\n"


def test_submit_propagates_errors(core):
    box = Sandbox.create(image="alpine:3")
    core.session.error = FlameError(FlameErrorCode.INTERNAL, "boom")
    with pytest.raises(FlameError) as exc:
        box.submit("ls").result()
    assert exc.value.message == "boom"


@pytest.mark.parametrize("state", [SessionState.OPEN, SessionState.SUSPENDING, SessionState.SUSPENDED, SessionState.CLOSED])
def test_commands_are_sent_without_asking_for_the_state(core, state):
    box = Sandbox.create(image="alpine:3")
    core.state = state
    for call in (lambda: box.run("ls"), lambda: box.submit("ls").result(), lambda: box.run_code("1"), lambda: box.submit_code("1").result()):
        assert call().ok
    # The server decides: it queues a command for a suspending or suspended sandbox until the resume.
    assert len(core.session.submitted) == 4
    assert core.get_calls == 0


def test_server_rejection_of_a_closed_sandbox_is_propagated(core):
    box = Sandbox.create(image="alpine:3")
    core.session.error = FlameError(FlameErrorCode.INVALID_ARGUMENT, "failed to create task: Session <sandbox-1> is closed")
    with pytest.raises(FlameError) as exc:
        box.run("ls")
    assert "is closed" in str(exc.value)
    future = box.submit("ls")
    with pytest.raises(FlameError) as exc:
        future.result()
    assert "is closed" in str(exc.value)


def test_state_mapping(core):
    box = Sandbox.create(image="alpine:3")
    for state, name in [
        (SessionState.OPEN, "open"),
        (SessionState.SUSPENDING, "suspending"),
        (SessionState.SUSPENDED, "suspended"),
        (SessionState.CLOSED, "closed"),
    ]:
        core.state = state
        assert box.state == name


def test_suspend_polls_until_suspended(core):
    box = Sandbox.create(image="alpine:3")
    with patch.object(sandbox_mod.time, "sleep") as sleep:
        box.suspend()
    assert core.suspended == 1
    assert core.state == SessionState.SUSPENDED
    sleep.assert_called_with(0.2)


def test_suspend_times_out(core):
    box = Sandbox.create(image="alpine:3")
    core.after_suspend = [SessionState.SUSPENDING] * 100
    clock = iter(range(0, 1000, 10))
    with patch.object(sandbox_mod.time, "sleep"), patch.object(sandbox_mod.time, "monotonic", lambda: next(clock)):
        with pytest.raises(FlameError) as exc:
            box.suspend(timeout=25)
    assert exc.value.code == FlameErrorCode.INTERNAL


def test_resume(core):
    box = Sandbox.create(image="alpine:3")
    core.state = SessionState.SUSPENDED
    with patch.object(sandbox_mod.time, "sleep"):
        box.resume()
    assert core.resumed == 1
    assert box.state == "open"
    box.run("ls")


def test_close_idempotent_and_blocks_use(core):
    box = Sandbox.create(image="alpine:3")
    box.close()
    box.close()
    assert core.session.closed is True
    with pytest.raises(FlameError) as exc:
        box.run("ls")
    assert exc.value.code == FlameErrorCode.INVALID_STATE


def test_close_can_retry_after_rpc_failure(core):
    box = Sandbox.create(image="alpine:3")
    error = FlameError(FlameErrorCode.INTERNAL, "response lost")
    with patch.object(core.session, "close", side_effect=[error, None]) as core_close:
        with pytest.raises(FlameError) as exc:
            box.close()
        assert exc.value is error
        assert box._session is core.session
        box.close()
        box.close()
    assert core_close.call_count == 2
    with pytest.raises(FlameError) as exc:
        box.run("ls")
    assert exc.value.code == FlameErrorCode.INVALID_STATE


def test_context_manager_closes(core):
    with Sandbox.create(image="alpine:3") as box:
        assert box.id == "sandbox-1"
    assert core.session.closed is True


@pytest.mark.parametrize("raw", [b"not-json", b'{"exit_code": 0}', b"\xff"])
def test_invalid_output_json(core, raw):
    box = Sandbox.create(image="alpine:3")
    core.session.result = raw
    with pytest.raises(FlameError) as exc:
        box.run("ls")
    assert exc.value.code == FlameErrorCode.INTERNAL


def test_sandbox_copies_mount_requests_and_restores_independent_file_handles(core):
    from dataclasses import FrozenInstanceError

    from flamepy import VolumeMount

    mounts = {"WorkSPACE": VolumeMount("/workspace", read_only=True)}
    core.session.volumes = {"workspace": mounts["WorkSPACE"]}
    box = Sandbox.create(image="alpine:3", volumes=mounts)
    assert core.create_kwargs["volumes"] == core.session.volumes
    mounts.clear()
    assert list(box.volumes) == ["workspace"]
    handle = box.volumes["workspace"]
    assert handle.name == "workspace"
    assert handle.mount_path == "/workspace"
    assert handle.read_only
    with pytest.raises(TypeError):
        box.volumes["other"] = handle
    with pytest.raises(FrozenInstanceError):
        handle.mount_path = "/other"
    box.close()
    # Closure does not revoke independent volume file methods.
    assert box.volumes["workspace"] is handle
    restored = Sandbox.connect("sandbox-1")
    assert restored.volumes == box.volumes


def test_sandbox_rejects_worker_source_in_client_mount_request(core):
    from flamepy import VolumeMount

    with pytest.raises(FlameError):
        Sandbox.create(image="alpine:3", volumes={"workspace": VolumeMount("/workspace", source="/host/private")})
    assert core.create_kwargs is None


@pytest.mark.parametrize("recoverable", [False, True])
def test_create_forwards_explicit_recovery_mode(core, recoverable):
    Sandbox.create(image="alpine:3", recoverable=recoverable)
    assert core.create_kwargs["recoverable"] is recoverable
