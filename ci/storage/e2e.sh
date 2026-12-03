#!/usr/bin/env bash
# Standalone, real-NFS CSI fixture. Never skip when mount/NFS support is missing.
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
STATE="${FLAME_STORAGE_E2E_DIR:-${RUNNER_TEMP:-/tmp}/flame-storage-e2e}"
# Official v4.11.0 multi-architecture manifest (registry.k8s.io).
DRIVER_IMAGE=registry.k8s.io/sig-storage/nfsplugin:v4.11.0@sha256:ce5b5ccd5eb099dfa2271f771c2dbcb7b51e0670e03a535834855521a2adc791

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

    docker pull "$DRIVER_IMAGE"
    docker image inspect "$DRIVER_IMAGE" --format '{{json .RepoDigests}}' > "$STATE/logs/driver-image.json"
    docker run --detach --name "$(cat "$STATE/container-name")" --privileged --network host \
        --mount "type=bind,src=$STATE/socket,dst=/csi,bind-propagation=rprivate" \
        --mount "type=bind,src=$STATE/driver-mounts,dst=/mounts,bind-propagation=rprivate" \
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

    bash "$ROOT/ci/docker/generate-certs.sh" -o "$STATE/certs"
}

diagnostics() {
    mkdir -p "$STATE/logs"
    uname -a > "$STATE/logs/kernel.txt"
    if [[ -f "$STATE/container-name" ]]; then
        docker logs "$(cat "$STATE/container-name")" > "$STATE/logs/nfs-driver.log" 2>&1 || true
    fi
    sudo exportfs -v 2>&1 | tee "$STATE/logs/exports.txt" >/dev/null || true
    findmnt -t nfs,nfs4 > "$STATE/logs/mounts.txt" 2>&1 || true
    sudo journalctl -u nfs-kernel-server --no-pager -n 100 2>&1 | tee "$STATE/logs/nfs-server.log" >/dev/null || true
    ls -la "$STATE/export" > "$STATE/logs/export-contents.txt" 2>&1 || true
}

cleanup() {
    [[ -f "$STATE/fixture-created" ]] || return 0
    if [[ -f "$STATE/session-manager.pid" ]]; then
        local manager_pid
        manager_pid="$(cat "$STATE/session-manager.pid")"
        # Only terminate the manager started for this fixture, even after a failed test.
        if [[ "$(ps -p "$manager_pid" -o args=)" == *"$STATE/cluster.yaml"* ]]; then
            kill "$manager_pid" || true
        fi
    fi
    if [[ -f "$STATE/container-name" ]]; then
        docker rm --force "$(cat "$STATE/container-name")" || true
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
    *) echo "Usage: $0 {setup|diagnostics|cleanup}" >&2; exit 2 ;;
esac
