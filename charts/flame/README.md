# Flame Helm Chart

This chart installs a static Flame cluster on Kubernetes:

- one `flame-session-manager`
- one `flame-object-cache` container in each executor-manager pod
- one privileged Host-shim `flame-executor-manager` per selected worker node

Kubernetes manages persistent FEM workers; Flame schedules application services
and tasks within those workers. The chart installs executor managers as a DaemonSet,
with host networking, host PID access, and root privileges. The object cache always runs
in that pod and uses the same host network, so each worker stores and serves its
own objects. With persistence enabled, cache files stay on the node's
`objectCache.persistence.hostPath` across pod restarts. Object storage uses the
filesystem as the durable source, with bounded streaming I/O and a storage-owned
LRU for verified part payloads. `objectCache.pool.size` defaults to `"256M"`;
set it to `"0"` to disable the part cache. `objectCache.pool.policy` defaults to
`"lru"`, the only supported policy. The size counts only ready payloads
resident in the LRU. In-flight reads and evicted bytes still held by readers or
returned chunks are outside the pool; it is not a total process memory limit.
Eviction releases memory without deleting persistent parts. Active GET requests
share one data-file descriptor per request; writes and metadata operations need
additional file-descriptor headroom.

## Upgrades and connection tests

The session manager uses `Recreate` so upgrades stop the previous writer before
the replacement opens the metadata directory. Expect a brief interruption
to the API when the session manager pod template changes.

With TLS enabled, `helm test` mounts only the configured cluster and cache CA
keys at the paths used by the generated client configuration. The test pod
does not need the server private keys.

## Session history retention

The session manager removes eligible Closed sessions older than
`cluster.history.retention`, defaulting to `"30days"`. Collection is always
enabled and runs every four hours. Active and suspended sessions remain
retained; `cluster.limits.maxSessions` limits Open sessions independently.

```yaml
cluster:
  history:
    retention: "30days"
```

Use a positive human-readable duration such as `"12h"` or `"7days"`.
Invalid, zero and overflowing durations fail startup. Restart the session
manager after changing retention. Expiration uses completion time, falling
back to creation time for legacy records without completion time. The Controller
lists Closed sessions in pages of 100 and checks their age in the GC loop.
Retirement trusts the Closed state established by the close path and leaves
executors and their retained services unchanged. The filesystem engine
moves each selected session directory into `.history/<uuid>` on the same
filesystem, without copying its payloads. Each pass traverses all Closed-session
pages, then recursively removes every child directory in `.history`, preserving
the root itself. Files and symlinks are skipped; a symlink history root is
rejected. Failed cleanup is retried on a later pass. Session admission is
released before this recursive removal begins.

Explicit session deletion removes its files immediately through the ordinary
delete operation. Age-based collection detaches history for cleanup during the
GC pass. Creating, opening, closing or resuming sessions may wait while a backend
delete or move is in progress; task creation in existing sessions can continue
while that backend operation is pending.

After restart, the next GC pass also removes history detached by an earlier
session-manager process. Detached
directories stay outside the live session namespace. Relative filesystem storage
paths resolve under `FLAME_HOME` (default `/usr/local/flame`). Object-cache
replicas reclaim orphaned session data through their own lifecycle. Increasing
retention cannot restore removed history.

## CSI volumes

Configure each FSM CSI Controller as an object with `endpoint` and optional
`parameters`. Endpoint-only controller strings are rejected. Clients normally
specify the volume name and capacity; FSM selects a configured driver
unless a driver is supplied explicitly. Selection has no ordering guarantee
and may differ for new volumes after restart. The selected driver is persisted
and immutable for each volume. FSM snapshots CSI parameters
from configuration internally for each new volume. Clients cannot override
those settings. Existing volumes keep their snapshot when configuration changes.

```yaml
cluster:
  volumes:
    nfs:
      endpoint: tcp://nfs-controller:10000
      parameters:
        server: "10.0.0.20"
        share: "/exports/flame"
        mountPermissions: "0770"
        onDelete: "retain"
  executors:
    volumes:
      nfs: unix:///run/flame-csi/nfs/node.sock
objectCache:
  volumes:
    nfs: unix:///run/flame-csi/nfs/node.sock
```

Worker and object-cache maps remain Node endpoint strings. Deploy the CSI
services and expose their sockets through the appropriate extra volumes and
mounts; this chart does not install a CSI driver. Then use
`flmctl create --volume media --capacity 1GiB`, `flmctl view -v media`, and
`flmctl delete --volume media` to manage a volume.

## Host workers

Select a dedicated worker pool using node labels and, when needed, taints and
tolerations. FEM discovers the whole host's CPU, memory, and GPU resources.
The Host shim launches services inside the FEM container.
For example:

```yaml
cluster:
  executors:
    shims: [host]
    devices: [gpu]
executorManager:
  hostNetwork: true
  hostPID: true
  securityContext:
    privileged: true
    runAsNonRoot: false
    runAsUser: 0
    runAsGroup: 0
  nodeSelector:
    kubernetes.io/os: linux
    flame.xflops.io/worker: "true"
  terminationGracePeriodSeconds: 300
```

`cluster.advertise` optionally selects the session manager's bind IP or network
interface regex, for both frontend and backend. For example, `"^eth0$"` selects
that Pod interface's first IPv4 address. Use an interface reachable by the
session-manager Service. The default empty value binds all IPv4 interfaces;
`cluster.endpoint` continues to supply the client address and frontend port.

`cluster.executors.devices` selects FEM device managers and defaults to `[gpu]`.
Set it to `[]` to disable device discovery and advertise CPU and memory only.
GPU is currently the implemented manager; configuring an unsupported device
name (such as `tpu`) fails FEM startup rather than silently skipping it.

FEM registers using its Pod hostname. Host-networked workers use
`ClusterFirstWithHostNet` DNS so the session-manager and cache Services resolve.
Workers assume the whole host is available to Flame. Use dedicated worker nodes
and leave FEM CPU and memory limits unset. Host discovery does not subtract
resources used by Kubernetes or other services. GPU workers require a compatible
image and host driver libraries.

For GPU workers, expose the host NVIDIA devices and driver libraries to FEM.
With GPU Operator drivers installed under `/run/nvidia`, add:

```yaml
executorManager:
  extraVolumes:
    - name: host-devices
      hostPath:
        path: /dev
        type: Directory
    - name: nvidia-driver
      hostPath:
        path: /run/nvidia
        type: DirectoryOrCreate
  extraVolumeMounts:
    - name: host-devices
      mountPath: /dev
    - name: nvidia-driver
      mountPath: /run/nvidia
      readOnly: true
  extraEnv:
    - name: LD_LIBRARY_PATH
      value: /run/nvidia/driver/usr/lib/x86_64-linux-gnu
    - name: PATH
      value: /usr/local/flame/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/run/nvidia/driver/usr/bin
```

These paths match x86_64 GPU Operator hosts; adapt them to the host driver
installation. Applications that use Triton (vLLM) compile a C helper at the first kernel
launch, which needs a C compiler and Python headers that the stock image does not have.
Use the `-devel` image of the release (`xflops/flame-executor-manager:<tag>-devel`, built from
`docker/Dockerfile.fem-devel`): set `executorManager.image.tag` to `<tag>-devel`, and keep
the driver `bin` directory last on `PATH`: the driver container's `gcc` cannot run from the
image, so listing that directory first would shadow the image's compiler.

NVML provides GPU discovery, and Host services inherit the devices
and library paths. CPU workers in the same DaemonSet report zero GPUs.

SRE must arrange a maintenance window and ensure workers have no tasks before
updating or deleting FEM Pods. Kubernetes enforces `terminationGracePeriodSeconds`;
FEM does not automatically drain tasks on termination. DaemonSet updates use
`OnDelete`, so config or image changes are applied by deleting worker Pods during
the maintenance window.

The session manager keeps its own security and networking settings. The object
cache shares the executor-manager pod's host network and host PID namespace.
Its container does not use the executor manager's privileged security context.
The chart does not create application Pods or use a Kubernetes provider.

Image versions are configurable through `global.imageTag`; each component can
also set its own `image.tag`. For testing with `latest`, use
`global.imagePullPolicy=Always` to pull the current image on each Pod start.

## Install

Executor limits have explicit application, session, and node scopes:

```yaml
cluster:
  limits:
    maxSessions: 1000
    application:
      maxExecutors: null
    session:
      maxExecutors: null
    node:
      maxExecutors: 128
```

`maxSessions` limits Open sessions; Closed sessions remain cached without tasks.
Optional application and session
`maxExecutors` values are hard ceilings: the scheduler applies the lower of the
cluster ceiling and the application's or session's requested `max_instances`.
A `null` ceiling leaves the requested limit in effect. Node `maxExecutors`
limits active executors on each node. Idle executors continue to count toward
application and node limits; binding executors count toward session limits.
An application or node ceiling of `0` prevents creating new executors; retained
executors can still bind within the session limit. A session ceiling of `0`
prevents binding or reserving executors for that session.

The previous `cluster.limits.maxExecutors` value has moved to
`cluster.limits.node.maxExecutors`. Update existing values files and `--set`
arguments before installing; the chart rejects the old key to avoid silently
discarding an existing limit.

Use `flame-system` as the default namespace. For each test iteration, uninstall
the existing release, update the Helm values, and install again:

```bash
helm uninstall flame --namespace flame-system --ignore-not-found --wait
# Update your Helm values for the next test.
helm install flame ./charts/flame --namespace flame-system --create-namespace \
  --set global.imageTag=latest --set global.imagePullPolicy=Always
```

For local Kind testing without persistent volumes:

```bash
helm install flame ./charts/flame \
  --namespace flame-system \
  --create-namespace \
  --set sessionManager.persistence.enabled=false \
  --set objectCache.persistence.enabled=false
```

Each worker advertises `grpc://<node-ip>:<port>` in the object references it
returns, or `grpcs://` when TLS is enabled. The chart sets that address from
the node IP through `FLAME_CACHE_ADVERTISE`, which is used when
`cache.advertise` is not set in the shared configuration. `cache.advertise` is
an optional network interface name or address; the old `networkInterface` value
is removed. Without either, a cache advertises the first private IPv4 address of
a non-loopback interface.

The chart supplies `FLAME_CACHE_ADVERTISE` as a full URL such as
`grpc://<node-ip>:<port>`, so the cache keeps listening on `0.0.0.0`. A full URL
or `IP:port` advertisement does not select a bind IP, even with a numeric host.
An explicit bare IP or interface selector in `cache.advertise` overrides that
environment value and restricts the listener to the selected address. The
listener port always comes from `cache.endpoint`. With neither setting,
listening remains wildcard even when references advertise an automatically
selected private IP. Cache startup logs show the bind and advertised addresses.

The node IP stays valid across pod restarts on that worker. It changes when
the node's IP changes. `objectCache.service.port` is bound on every worker, so
only one cache can run on a node.

Writes go through the load-balanced `ClusterIP` Service, which selects the
executor-manager pods. Reads dial the node IP named by the reference. With
`tls.enabled=true` the cache certificate must be valid for those node IPs.

## Verify

```bash
helm test flame --namespace flame-system
kubectl -n flame-system get pods,svc
```

Port-forward for local inspection:

```bash
kubectl -n flame-system port-forward svc/flame-session-manager 8080:8080
kubectl -n flame-system port-forward svc/flame-object-cache 9090:9090
```

Then configure local clients:

```bash
export FLAME_ENDPOINT=http://127.0.0.1:8080
export FLAME_CACHE_ENDPOINT=grpc://127.0.0.1:9090
```

Port-forwarded cache endpoints are suitable for local inspection with the
chart's default wildcard listener. If an explicit bare-IP/interface override
binds a non-loopback address, the cache no longer accepts the pod-namespace
loopback connections used by port-forwarding; use the selected address or a
cache proxy instead. Package deployment flows should use a cache endpoint
reachable by both the client and executor-manager pods.

## External access

The chart creates and configures only in-cluster Services. It does not create,
configure, or record external LoadBalancers, gateways, certificates, DNS
names, or routes. A site administrator who wants external access must provide
both external paths independently:

- a frontend-only LoadBalancer for the session manager; and
- a gRPC proxy and LoadBalancer for the object cache.

The session-manager LoadBalancer must expose only the frontend port and route
it to the Flame session-manager Service. The backend/executor-facing port must
remain internal.

The object-cache proxy must:

- accept plaintext HTTP/2 gRPC or gRPC over TLS at its public address,
  matching the client endpoint scheme;
- when using TLS, present a certificate valid for that address;
- route initial operations without `x-flame-object-cache` to the Flame
  object-cache Service on `objectCache.service.port`; and
- accept an owning cache endpoint from an object reference in the
  `x-flame-object-cache` gRPC metadata header and route it to that specific
  cache replica.

The gateway must restrict replica routing to endpoints belonging to the Flame
object-cache Service; it must not act as an unrestricted dynamic forward proxy.
The object-cache Service remains `ClusterIP`. The external LoadBalancer must
not directly expose the executor-manager pods or the cache port on the nodes.

The external cache endpoint is `grpc-proxy://<address>:<proxy-port>` for
plaintext HTTP/2 or `grpcs-proxy://<address>:<proxy-port>` for TLS. Both require
an explicit port and an administrator-managed gateway listener matching the
selected transport. Clients send the owning cache replica endpoint as
`x-flame-object-cache` metadata for operations on a returned object reference. The chart-managed client
configuration always uses the in-cluster Services. The site administrator
creates a separate external configuration with the session-manager
LoadBalancer endpoint and the selected proxy endpoint; both configurations use the same schema.
