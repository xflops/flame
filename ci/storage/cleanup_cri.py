"""Delete only fixture-journal-owned CRI sandboxes before source unmount."""

import argparse
import importlib
import json
import sys
import tempfile
from pathlib import Path

import grpc
from grpc_tools import protoc


def cleanup(state: Path):
    journals = list((state / "runtime-volumes/cri/journals").glob("*.json"))
    if not journals:
        return
    # A malformed journal cannot safely grant cleanup ownership.
    executors = []
    for journal in journals:
        publications = json.loads(journal.read_text())
        assert isinstance(publications, list), journal
        executors.append(journal.stem)
    if not executors:
        return
    assert Path("/run/containerd/containerd.sock").is_socket(), (
        "Cannot retire CRI publications without confirming container deletion"
    )
    with tempfile.TemporaryDirectory(prefix="flame-cri-cleanup-") as generated:
        source = Path(__file__).resolve().parents[2] / "cri/protos"
        assert (
            protoc.main(
                [
                    "grpc_tools.protoc",
                    f"-I{source}",
                    f"--python_out={generated}",
                    f"--grpc_python_out={generated}",
                    str(source / "cri.proto"),
                ]
            )
            == 0
        )
        sys.path.insert(0, generated)
        cri = importlib.import_module("cri_pb2")
        client = importlib.import_module("cri_pb2_grpc")
        with grpc.insecure_channel("unix:///run/containerd/containerd.sock") as channel:
            runtime = client.RuntimeServiceStub(channel)
            for executor in executors:
                labels = {
                    "io.xflops.flame.managed-by": "executor-manager",
                    "io.xflops.flame.executor-id": executor,
                }
                sandboxes = runtime.ListPodSandbox(
                    cri.ListPodSandboxRequest(
                        filter=cri.PodSandboxFilter(label_selector=labels)
                    ),
                    timeout=10,
                )
                for sandbox in sandboxes.items:
                    if any(
                        sandbox.labels.get(key) != value
                        for key, value in labels.items()
                    ):
                        continue
                    for operation, request in [
                        (runtime.StopPodSandbox, cri.StopPodSandboxRequest),
                        (runtime.RemovePodSandbox, cri.RemovePodSandboxRequest),
                    ]:
                        try:
                            operation(request(pod_sandbox_id=sandbox.id), timeout=30)
                        except grpc.RpcError as error:
                            if error.code() != grpc.StatusCode.NOT_FOUND:
                                raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state", required=True, type=Path)
    cleanup(parser.parse_args().state.resolve())
