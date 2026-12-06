# Standalone NFS CSI lifecycle acceptance

`NFS CSI Lifecycle E2E` runs on Linux in the main pull-request/push workflow.
It consumes the native package and does not depend on the container image builds,
Kubernetes, kubelet, PV/PVC objects, or an external CSI provisioner. Both release
publication branches require it. A failed package prerequisite makes this job
fail explicitly rather than report a skipped acceptance check.

The fixture starts a loopback-only kernel NFS export and the official
`registry.k8s.io/sig-storage/nfsplugin:v4.11.0` container, pinned to its official
multi-architecture manifest digest in `e2e.sh`. It records the resolved image
digest and kernel version in its diagnostics. The CSI daemon uses a local
Unix socket, host networking, explicit privileged mount access, and explicit bind
mount propagation: temporary Controller mounts stay private, while a dedicated
worker publication root is shared with the host at the same absolute path. A host
NFSv4.1 mount/write/unmount preflight is mandatory. Missing NFS modules or mount
privileges fail the job; there is no emulation or capability skip.

The native Session Manager uses filesystem metadata and the frontend's existing
TLS configuration. The client verifies the server using the fixture's root CA;
volume operations share the FE authentication path used by other resources.
The test covers canonical names, matching retries, conflicting attributes,
get/list, delete, and recreation with a new internal UUID. Create acknowledges
persisted intent with `Provisioning`; delete acknowledges persisted `Deleting`.
The manager alone performs CSI work. The test polls metadata/events for
completion instead of treating RPC acceptance as backend completion.
It checks the actual export for the UUID-named directory created and deleted by
the CSI Controller. A second native `mounts.py` acceptance run starts FEM and a
lightweight Python Host service. Host passes each session's published source
in `VolumeMount.source` without installing the requested destination. The service
writes through that NFS source, reuses the same process for an identical volume
map, and requires a new executor for a different volume. It checks read-only
writes fail with EROFS and node publications stay reserved until executor release.
It also checks deletion rejection while in use,
removal of cleanup journals, absence of remaining Node publication mounts and final
backend deletion. The service does not require ObjectCacheService. Root,
Node mount privileges and writable cgroup v2 CPU/memory delegation are mandatory;
missing runtime prerequisites fail the fixture.

A third run configures the same containerd/gVisor setup used by the CRI E2E job
and runs the service in an image built from this checkout's Python SDK. It
verifies creation-time CRI destination mounts, container-visible `VolumeMount.source`
paths, read/write and read-only NFS
access, reuse of the same service for an identical mount map, and a new service
when the requested volume or destination changes. Container mounts and their
volume-use reservations remain until executor release for both runtimes; cleanup must finish
before backend deletion. The fixture does not claim flmbox sandbox mount
acceptance.

For recovery, an in-process gRPC proxy forwards opaque CSI messages to the
real NFS driver, then deliberately loses the first successful CreateVolume and
DeleteVolume replies. The accepted RPCs still succeed; CSI failures appear as
lifecycle events while the volume remains pending. Retries remain blocked
while the test verifies persisted intent/events and restarts Session Manager.
Releasing the fault must reconcile with the same identity and leave exactly
one directory (create), or no directory or metadata (delete). This proxy is
fault injection, not a mock storage backend.

On a disposable Linux machine with Docker, sudo, NFS packages and a built package:

```sh
export FLAME_STORAGE_E2E_DIR=/tmp/flame-storage-e2e
bash ci/storage/e2e.sh setup
uv run --project sdk/python python ci/storage/lifecycle.py \
  --binary flame-package/package/bin/flame-session-manager \
  --state "$FLAME_STORAGE_E2E_DIR"
python_bin="$(uv run --project sdk/python python -c 'import sys; print(sys.executable)')"
sudo env PATH="$PATH" "$python_bin" ci/storage/mounts.py \
  --binary flame-package/package/bin/flame-session-manager \
  --worker flame-package/package/bin/flame-executor-manager \
  --state "$FLAME_STORAGE_E2E_DIR"
# Optional CRI run after configuring containerd/gVisor and caching the
# localhost:5000/flame-storage-service:ci image as in .github/workflows/e2e.yaml:
sudo env PATH="$PATH" "$python_bin" ci/storage/mounts.py \
  --binary flame-package/package/bin/flame-session-manager \
  --worker flame-package/package/bin/flame-executor-manager \
  --state "$FLAME_STORAGE_E2E_DIR" --shim cri
bash ci/storage/e2e.sh diagnostics
bash ci/storage/e2e.sh cleanup
```

Always run diagnostics and cleanup after failures. CI does this unconditionally
and uploads only `logs/`, never the fixture's private TLS keys. Cleanup removes
the CSI container and its temporary mount namespace, unmounts a failed preflight,
deletes only journal-owned CRI sandboxes, kills only journal-owned Host executor
cgroups, ordinarily unmounts its worker publications and removes only this
fixture's NFS export. Metadata remains local for diagnosis.
The tests use port 18080 (frontend) and 18081 (backend) and should run without
another process bound to those ports.

The proxy's own behavior can be checked without NFS:

```sh
uv run --project sdk/python python -m unittest discover -s ci/storage -p 'test_*.py'
```

Pinned driver interface references:

- [Official v4.11.0 daemon flags](https://github.com/kubernetes-csi/csi-driver-nfs/blob/v4.11.0/cmd/nfsplugin/main.go)
- [Official Controller deployment and image](https://github.com/kubernetes-csi/csi-driver-nfs/blob/v4.11.0/deploy/csi-nfs-controller.yaml)
- [Controller directory provisioning/deletion](https://github.com/kubernetes-csi/csi-driver-nfs/blob/v4.11.0/pkg/nfs/controllerserver.go)
