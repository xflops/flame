"""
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
"""

import inspect
import json
import os
import time
import uuid
from contextlib import ExitStack, closing

import flamepy
import flamepy.app as app
import pytest
from flamepy.proto.types_pb2 import ExecutorState, NodeState

from common.app import initialized_app


def _probe():
    """Runs in flmexec with only Python and the host CUDA driver."""
    import ctypes as c
    import json
    import os
    import uuid

    cuda = c.CDLL("libcuda.so.1")

    def call(name, *args):
        status = getattr(cuda, name)(*args)
        if status:
            raise RuntimeError(f"{name} returned CUDA error {status}")

    call("cuInit", 0)
    count = c.c_int()
    call("cuDeviceGetCount", c.byref(count))
    devices = []
    for index in range(count.value):
        device = c.c_int()
        call("cuDeviceGet", c.byref(device), index)
        uid = (c.c_ubyte * 16)()
        call("cuDeviceGetUuid", uid, device)
        devices.append(f"GPU-{uuid.UUID(bytes=bytes(uid))}")

        context = c.c_void_p()
        call("cuDevicePrimaryCtxRetain", c.byref(context), device)
        call("cuCtxSetCurrent", context)
        ptr = c.c_uint64()
        values = (c.c_uint32 * 1024)()
        size = c.c_size_t(c.sizeof(values))
        call("cuMemAlloc_v2", c.byref(ptr), size)
        try:
            pattern = 0x13572468 + index
            call("cuMemsetD32_v2", ptr, pattern, c.c_size_t(len(values)))
            call("cuMemcpyDtoH_v2", values, ptr, size)
            if any(value != pattern for value in values):
                raise RuntimeError(f"CUDA readback mismatch on {devices[-1]}")
        finally:
            call("cuMemFree_v2", ptr)
            call("cuDevicePrimaryCtxRelease", device)
    print(json.dumps([os.environ["CUDA_VISIBLE_DEVICES"].split(","), devices]))


@pytest.fixture(scope="module")
def gpu_capacity():
    capacities = [node.status.allocatable.gpu for node in flamepy.list_nodes() if node.status.state == NodeState.Ready]
    if not any(capacities):
        pytest.skip("No Ready Flame node advertises GPUs")
    # A full-width request fits exactly once on each largest node.
    width = max(capacities)
    return width, capacities.count(width)


@pytest.fixture(scope="module")
def gpu_app(gpu_capacity):
    # Keep retention short without modifying the cluster's built-in application.
    template = flamepy.get_application("flmexec")
    name = f"gpu-e2e-{uuid.uuid4().hex[:10]}"
    attributes = flamepy.ApplicationAttributes(
        shim=template.shim,
        command=template.command,
        arguments=template.arguments,
        environments=template.environments,
        delay_release=1,
    )
    flamepy.register_application(name, attributes)
    try:
        yield name
    finally:
        flamepy.unregister_application(name)


def _session(app_name, gpus, minimum=1):
    resources = flamepy.ResourceRequirement(cpu=1, memory=512 * 1024**2, gpu=gpus)
    return closing(flamepy.create_session(app_name, resreq=resources, min_instances=minimum, max_instances=1))


def _probe_request():
    code = inspect.getsource(_probe) + "\n_probe()"
    return json.dumps({"language": "python", "runtime": None, "code": code, "input": None}).encode()


def _probe_devices(future, expected):
    response = json.loads(future.result(timeout=120))
    output = bytes(response["data"]).decode()
    visible, actual = json.loads(output.strip().splitlines()[-1])
    assert len(actual) == len(set(actual)) == expected, output
    assert visible == actual, output
    return set(actual)


def test_oversized_gpu_task_stays_pending_while_single_gpu_task_runs(gpu_capacity, gpu_app):
    width, _ = gpu_capacity
    request = _probe_request()
    with _session(gpu_app, width + 1, minimum=0) as oversized, _session(gpu_app, 1) as single:
        task = oversized.create_task(request)
        _probe_devices(single.submit(request), 1)
        assert oversized.get_task(task.id).state == flamepy.TaskState.PENDING


def _allocate_wave(gpu_app, width, count):
    # Keep one executor bound per session so a fast worker cannot run two probes.
    with ExitStack() as stack:
        sessions = [stack.enter_context(_session(gpu_app, width)) for _ in range(count)]
        request = _probe_request()
        futures = [session.submit(request) for session in sessions]
        devices = set()
        for future in futures:
            assigned = _probe_devices(future, width)
            assert devices.isdisjoint(assigned), f"Shared GPUs: {devices & assigned}"
            devices.update(assigned)

        ids = {session.id for session in sessions}
        bound = {e.status.session_id: e.metadata.id for e in flamepy.list_executors() if e.status.state == ExecutorState.ExecutorBound and e.status.session_id in ids}
        assert bound.keys() == ids
        return devices, set(bound.values())


def _wait_for_release(executors):
    # Idle executors retain their devices until the application release delay expires.
    deadline = time.monotonic() + 180
    while True:
        remaining = {e.metadata.id for e in flamepy.list_executors() if e.metadata.id in executors and e.status.state != ExecutorState.ExecutorReleased}
        if not remaining:
            break
        assert time.monotonic() < deadline, f"GPU executors were not released: {remaining}"
        time.sleep(1)


def test_gpu_isolation_release_and_reuse(gpu_capacity, gpu_app):
    width, count = gpu_capacity
    devices, executors = _allocate_wave(gpu_app, width, count)
    _wait_for_release(executors)
    reused, replacements = _allocate_wave(gpu_app, width, count)
    assert replacements.isdisjoint(executors)
    assert reused == devices


@pytest.mark.skipif(os.environ.get("FLAME_E2E_VLLM") != "1", reason="Set FLAME_E2E_VLLM=1 for GPU inference")
@pytest.mark.timeout(1200)
def test_app_vllm_inference(gpu_capacity, tmp_path, monkeypatch):
    # Package only this service's dependencies, independent of the caller's project.
    monkeypatch.chdir(tmp_path)
    name = f"gpu-infer-{uuid.uuid4().hex[:10]}"
    with initialized_app(name, dependencies=["vllm==0.33.0"]):

        @app.service(resreq="cpu=1,mem=12g,gpu=1")
        class Engine:
            def __init__(self):
                import os

                os.environ.setdefault("VLLM_RPC_BASE_PATH", "/tmp")
                os.environ.setdefault("VLLM_USE_FLASHINFER_SAMPLER", "0")
                from vllm import LLM

                self.model = LLM(
                    model="facebook/opt-125m",
                    tensor_parallel_size=1,
                    gpu_memory_utilization=0.1,
                    max_model_len=512,
                    enforce_eager=True,
                    attention_config={"backend": "TRITON_ATTN"},
                )

            def generate(self, prompt):
                import torch
                from vllm import SamplingParams

                output = self.model.generate([prompt], SamplingParams(temperature=0, max_tokens=8, ignore_eos=True))[0]
                return torch.cuda.device_count(), output.prompt, output.outputs[0].token_ids

        engine = Engine.remote()
        prompt = "The capital of France is"
        count, echoed, tokens = engine.generate(prompt).get()
        assert count == 1
        assert echoed == prompt
        assert len(tokens) == 8 and all(token >= 0 for token in tokens)
        executors = {e.metadata.id for e in flamepy.list_executors() if e.spec.application == name}
        assert executors

    # The vLLM engine spawns child processes which must exit before GPU release.
    _wait_for_release(executors)


def _assert_gang_blocked(name, size):
    # Even a single missing slot must prevent the entire batch from binding.
    sessions = list(flamepy.list_sessions(application=name))
    assert len(sessions) == 1
    session_id = sessions[0].id
    deadline = time.monotonic() + 30
    while flamepy.get_session(session_id).pending != size:
        assert time.monotonic() < deadline, "Batch did not queue in full"
        time.sleep(0.1)
    until = time.monotonic() + 2
    while time.monotonic() < until:
        assert not any(e.status.session_id == session_id for e in flamepy.list_executors())
        assert flamepy.get_session(session_id).pending == size
        time.sleep(0.2)


@pytest.mark.skipif(os.environ.get("FLAME_E2E_TORCH") != "1", reason="Set FLAME_E2E_TORCH=1 for the PyTorch GPU gang")
@pytest.mark.timeout(1200)
def test_app_pytorch_gpu_gang(gpu_capacity, gpu_app, tmp_path, monkeypatch):
    width, size = gpu_capacity
    if size < 2:
        pytest.skip("A gang needs two or more workers with the same maximum GPU capacity")

    monkeypatch.chdir(tmp_path)
    name = f"gpu-gang-{uuid.uuid4().hex[:10]}"
    with initialized_app(name, dependencies=["torch==2.8.0"]):

        @app.service(autoscale=False, warmup=size, batch_size=size, resreq=f"cpu=1,mem=4g,gpu={width}")
        class Member:
            def multiply(self):
                import os
                import time

                import flamepy
                import torch

                context = app.context()
                rank = int(context.task_id) % context.batch_size
                # A fast member must not take another rank while peers install PyTorch.
                deadline = time.monotonic() + 600
                while True:
                    session = flamepy.get_session(context.session_id)
                    if session.running + session.succeed == context.batch_size:
                        break
                    if session.failed or time.monotonic() >= deadline:
                        raise RuntimeError(f"GPU gang did not start together: {context.session_id}")
                    time.sleep(0.5)
                devices = []
                for index in range(torch.cuda.device_count()):
                    matrix = torch.tensor([[1.0, 2.0], [3.0, 4.0]], device=f"cuda:{index}")
                    result = (matrix @ matrix).cpu().tolist()
                    devices.append((str(torch.cuda.get_device_properties(index).uuid), result))
                return rank, context.batch_size, os.environ["CUDA_VISIBLE_DEVICES"], devices

        with _session(gpu_app, width) as blocker:
            _probe_devices(blocker.submit(_probe_request()), width)
            member = Member.remote()
            tasks = [member.multiply() for _ in range(size)]
            _assert_gang_blocked(name, size)

        results = app.get(tasks)
        assert sorted(rank for rank, *_ in results) == list(range(size))
        seen = set()
        for _, batch_size, visible, devices in results:
            assert batch_size == size
            assert len(devices) == width
            assert visible.split(",") == [f"GPU-{uid}" for uid, _ in devices]
            for uid, result in devices:
                assert uid not in seen
                seen.add(uid)
                assert result == [[7, 10], [15, 22]]
