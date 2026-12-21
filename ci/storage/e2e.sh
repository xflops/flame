#!/usr/bin/env bash
# Standalone, real-NFS CSI fixture. Never skip when mount/NFS support is missing.
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
STATE="${FLAME_STORAGE_E2E_DIR:-${RUNNER_TEMP:-/tmp}/flame-storage-e2e}"
# Official v4.11.0 multi-architecture manifest (registry.k8s.io).
DRIVER_IMAGE=registry.k8s.io/sig-storage/nfsplugin:v4.11.0@sha256:ce5b5ccd5eb099dfa2271f771c2dbcb7b51e0670e03a535834855521a2adc791
# Official Docker Hub OCI index for envoyproxy/envoy:v1.36.4.
ENVOY_IMAGE=envoyproxy/envoy:v1.36.4@sha256:08acc53db6f4ac46e77e36b203c5254b4a2549869314bb54cf97aab81baa4566

# shellcheck source=ci/storage/services.sh
source "$ROOT/ci/storage/services.sh"
# shellcheck source=ci/storage/cri.sh
source "$ROOT/ci/storage/cri.sh"

gateway_config() {
    local ports
    ports="$(jq -cn --args '$ARGS.positional | map(tonumber) |
        if length > 0 and length == (unique | length) and
            all(.[]; . >= 1 and . <= 65535 and . == floor)
        then . else error("expected distinct backend ports between 1 and 65535") end' -- "$@")"
    # Both Python proxy schemes use the same volume routes and TLS upstreams.
    jq --argjson ports "$ports" '
        .static_resources.listeners |= (. + [(
            .[0] | .name = "volume-gateway-plaintext" |
            .address.socket_address.port_value = 19093 |
            del(.filter_chains[].transport_socket)
        )]) |
        .static_resources.clusters[0].load_assignment.endpoints[0].lb_endpoints =
        ($ports | map({endpoint: {address: {socket_address: {
            address: "127.0.0.1", port_value: .
        }}}}))' "$ROOT/ci/storage/docker/envoy.json"
}

gateway_stop() {
    [[ -f "$STATE/gateway-container-name" ]] || return 0
    local name
    name="$(cat "$STATE/gateway-container-name")"
    if ! docker container inspect "$name" >/dev/null 2>&1; then return 0; fi
    [[ "$(docker inspect --format '{{index .Config.Labels "io.xflops.flame.storage-fixture"}}' "$name")" == "$STATE" ]] || {
        echo "Refusing to stop gateway owned by another fixture: $name" >&2
        return 1
    }
    docker logs "$name" 2>&1 | sudo tee -a "$STATE/logs/envoy.log" >/dev/null || true
    docker rm --force "$name"
}

gateway_start() {
    local image name
    gateway_stop
    gateway_config "$@" > "$STATE/gateway.json"
    image="$(cat "$STATE/envoy-image")"
    [[ "$image" == *@sha256:* ]] || { echo 'Envoy image must be digest pinned' >&2; return 1; }
    name="flame-storage-envoy-$(printf '%s' "$STATE" | sha256sum | cut -c1-12)"
    printf '%s\n' "$name" > "$STATE/gateway-container-name"
    # The image entrypoint drops privileges unless ENVOY_UID is explicitly zero.
    docker run --detach --name "$name" --network host --user 0:0 --env ENVOY_UID=0 \
        --label "io.xflops.flame.storage-fixture=$STATE" \
        --mount "type=bind,src=$STATE/gateway.json,dst=/etc/envoy/envoy.json,readonly" \
        --mount "type=bind,src=$STATE/certs,dst=/etc/flame-certs,readonly" \
        "$image" -c /etc/envoy/envoy.json --log-level info
    for _ in $(seq 1 30); do
        if curl --noproxy '*' --fail --silent --max-time 1 http://127.0.0.1:19099/ready; then return 0; fi
        [[ "$(docker inspect --format '{{.State.Running}}' "$name")" == true ]] || break
        sleep 1
    done
    docker logs "$name" >&2
    echo 'Envoy did not become ready' >&2
    return 1
}

setup() {
    [[ "$(uname -s)" == Linux ]] || { echo 'Storage E2E requires Linux' >&2; exit 1; }
    [[ "$STATE" == /* && "$STATE" != *[[:space:]]* ]] || { echo 'Use an absolute state path without whitespace' >&2; exit 1; }
    [[ ! -e "$STATE/fixture-created" ]] || { echo "Fixture already exists: $STATE" >&2; exit 1; }
    mkdir -p "$STATE"/{logs,export,preflight,socket,driver-mounts,certs,home}
    touch "$STATE/fixture-created"
    printf '%s\n' "flame-storage-csi-${GITHUB_RUN_ID:-local}" > "$STATE/container-name"
    printf '%s\n' "/etc/exports.d/flame-storage-${GITHUB_RUN_ID:-local}.exports" > "$STATE/export-file"

    sudo modprobe nfsd
    sudo mkdir -p /etc/exports.d
    printf '%s 127.0.0.1(rw,sync,no_subtree_check,no_root_squash,insecure)\n' "$STATE/export" \
        | sudo tee "$(cat "$STATE/export-file")" >/dev/null
    sudo systemctl start rpcbind nfs-kernel-server
    sudo exportfs -ra

    # Check the runner really supports NFS mounts and writes before starting CSI.
    sudo mount -t nfs -o vers=4.1 "127.0.0.1:$STATE/export" "$STATE/preflight"
    sudo touch "$STATE/preflight/real-nfs-preflight"
    test -f "$STATE/export/real-nfs-preflight"
    sudo rm "$STATE/preflight/real-nfs-preflight"
    sudo umount "$STATE/preflight"

    # Node publications must propagate back to the native worker. Keep the
    # Controller temporary mount directory private, sharing only this test root.
    mkdir -p "$STATE/runtime-volumes"
    sudo mount --bind "$STATE/runtime-volumes" "$STATE/runtime-volumes"
    sudo mount --make-rshared "$STATE/runtime-volumes"
    local tool
    for tool in findmnt mountpoint; do
        command -v "$tool" >/dev/null
    done
    test -f /sys/fs/cgroup/cgroup.controllers
    sudo mkdir -p /sys/fs/cgroup/flame
    printf '+cpu +memory\n' | sudo tee /sys/fs/cgroup/cgroup.subtree_control >/dev/null
    printf '+cpu +memory\n' | sudo tee /sys/fs/cgroup/flame/cgroup.subtree_control >/dev/null

    docker pull "$DRIVER_IMAGE"
    docker pull "$ENVOY_IMAGE"
    printf '%s\n' "$ENVOY_IMAGE" > "$STATE/envoy-image"
    docker image inspect "$ENVOY_IMAGE" --format '{{json .RepoDigests}}' > "$STATE/logs/envoy-image.json"
    docker image inspect "$DRIVER_IMAGE" --format '{{json .RepoDigests}}' > "$STATE/logs/driver-image.json"
    docker run --detach --name "$(cat "$STATE/container-name")" --privileged --network host \
        --mount "type=bind,src=$STATE/socket,dst=/csi,bind-propagation=rprivate" \
        --mount "type=bind,src=$STATE/driver-mounts,dst=/mounts,bind-propagation=rprivate" \
        --mount "type=bind,src=$STATE/runtime-volumes,dst=$STATE/runtime-volumes,bind-propagation=rshared" \
        "$DRIVER_IMAGE" --endpoint=unix:///csi/csi.sock --nodeid=flame-storage-e2e \
        --working-mount-dir=/mounts --default-ondelete-policy=delete --v=5
    for _ in $(seq 1 60); do
        if [[ -S "$STATE/socket/csi.sock" ]]; then
            # The daemon runs as root; only this test runner gets socket access.
            sudo chown "$(id -u):$(id -g)" "$STATE/socket/csi.sock"
            break
        fi
        [[ "$(docker inspect --format '{{.State.Running}}' "$(cat "$STATE/container-name")")" == true ]]
        sleep 1
    done
    test -S "$STATE/socket/csi.sock"

    bash "$ROOT/ci/docker/generate-certs.sh" -o "$STATE/certs" -s localhost,127.0.0.1,10.250.0.1
}

diagnostics() {
    mkdir -p "$STATE/logs"
    uname -a > "$STATE/logs/kernel.txt"
    if [[ -f "$STATE/container-name" ]]; then
        docker logs "$(cat "$STATE/container-name")" > "$STATE/logs/nfs-driver.log" 2>&1 || true
    fi
    if [[ -f "$STATE/gateway-container-name" ]] &&
        docker container inspect "$(cat "$STATE/gateway-container-name")" >/dev/null 2>&1; then
        # Gateway teardown may have created this log as root.
        docker logs "$(cat "$STATE/gateway-container-name")" 2>&1 |
            sudo tee -a "$STATE/logs/envoy.log" >/dev/null || true
    fi
    sudo exportfs -v 2>&1 | tee "$STATE/logs/exports.txt" >/dev/null || true
    findmnt -t nfs,nfs4 > "$STATE/logs/mounts.txt" 2>&1 || true
    sudo find "$STATE/runtime-volumes" -path '*/journals/*.json' -exec cat {} \; 2>/dev/null | tee "$STATE/logs/mount-journals.json" >/dev/null || true
    sudo journalctl -u nfs-kernel-server --no-pager -n 100 2>&1 | tee "$STATE/logs/nfs-server.log" >/dev/null || true
    ls -la "$STATE/export" > "$STATE/logs/export-contents.txt" 2>&1 || true
}

cleanup() {
    [[ -f "$STATE/fixture-created" ]] || return 0
    service_stop object-cache-a
    service_stop object-cache-b
    gateway_stop
    service_stop executor-manager
    # Delete journal-owned CRI workloads before retiring their Node sources.
    # A cleanup failure stays fatal so no live consumer loses its publication.
    if [[ -d "$STATE/runtime-volumes/cri/journals" ]]; then
        cleanup_cri
    fi
    # Kill only Host executor cgroups owned by this fixture's journals before
    # unmounting. Never recursively remove a directory through a live mount.
    if [[ -d "$STATE/runtime-volumes/host/journals" ]]; then
        local journal executor_id
        while IFS= read -r journal; do
            executor_id="$(basename "$journal" .json)"
            if [[ "$executor_id" =~ ^[A-Za-z0-9_-]+$ && -f "/sys/fs/cgroup/flame/$executor_id/cgroup.kill" ]]; then
                printf '1\n' | sudo tee "/sys/fs/cgroup/flame/$executor_id/cgroup.kill" >/dev/null
            fi
        done < <(sudo find "$STATE/runtime-volumes/host/journals" -maxdepth 1 -name '*.json')
    fi
    local target
    while IFS= read -r target; do
        case "$target" in
            "$STATE/runtime-volumes/host/targets/"*|"$STATE/runtime-volumes/cri/targets/"*)
                sudo umount "$target" ;;
            "$STATE/runtime-volumes/"*/cache/targets/*)
                sudo umount "$target" ;;
        esac
    done < <(findmnt -rn -o TARGET | sort -ru)
    service_stop session-manager
    if [[ -f "$STATE/container-name" ]]; then
        docker rm --force "$(cat "$STATE/container-name")" || true
    fi
    if [[ "$(docker inspect --format '{{index .Config.Labels "io.xflops.flame.storage-fixture"}}' flame-storage-registry 2>/dev/null || true)" == "$STATE" ]]; then
        docker rm --force flame-storage-registry
    fi
    if mountpoint -q "$STATE/runtime-volumes"; then
        sudo umount "$STATE/runtime-volumes"
    fi
    if mountpoint -q "$STATE/preflight"; then
        sudo umount "$STATE/preflight"
    fi
    if [[ -f "$STATE/export-file" ]]; then
        sudo rm -f "$(cat "$STATE/export-file")"
        sudo exportfs -ra
    fi
    # Preserve logs, certificates and metadata locally for diagnosis; CI uploads logs only.
}

case "${1:-}" in
    setup) setup ;;
    diagnostics) diagnostics ;;
    cleanup) cleanup ;;
    gateway-config) shift; gateway_config "$@" ;;
    gateway-start) shift; gateway_start "$@" ;;
    gateway-stop) gateway_stop ;;
    install-crictl) install_crictl ;;
    cluster-config) cluster_config "${2:-lifecycle}" ;;
    sandbox-config) sandbox_config ;;
    manager-start) shift; manager_start "$@" ;;
    manager-stop) service_stop session-manager ;;
    worker-start) shift; worker_start "$@" ;;
    worker-stop) service_stop executor-manager ;;
    cache-start) shift; cache_start "$@" ;;
    cache-stop) service_stop "object-cache-${2:?cache name required}" "${3:-stop}" ;;
    client-config) client_config ;;
    rust-test) shift; rust_test "$@" ;;
    run-transfers) shift; run_transfers "$@" ;;
    *) echo "Usage: $0 {setup|diagnostics|cleanup|gateway-config PORT...|gateway-start PORT...|gateway-stop}" >&2; exit 2 ;;
esac
