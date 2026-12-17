#!/usr/bin/env bash
# Sourced by e2e.sh: fixture configuration and native service lifecycle.

cluster_config() {
    local mode="${1:-lifecycle}" address=127.0.0.1 socket=socket/csi.sock shim=host
    case "$mode" in
        lifecycle) socket=proxy.sock ;;
        host|transfers) ;;
        cri) address=10.250.0.1; shim=cri ;;
        *) echo "Unknown storage fixture mode: $mode" >&2; return 2 ;;
    esac
    jq -n --arg state "$STATE" --arg address "$address" --arg socket "$socket" --arg shim "$shim" '
        {cluster: {name: "storage-e2e", endpoint: ("https://" + $address + ":18080"),
        advertise: $address,
        volumes: {nfs: {endpoint: ("unix://" + $state + "/" + $socket),
        parameters: {server: "127.0.0.1", share: ($state + "/export"),
        onDelete: "delete", mountPermissions: "0777"}}},
        executors: {shims: [$shim], devices: [], volumes: {nfs: ("unix://" + $state + "/socket/csi.sock")}},
        tls: {cert_file: ($state + "/certs/server.crt"), key_file: ($state + "/certs/server.key"),
        ca_file: ($state + "/certs/ca.crt")}}}'
}

sandbox_config() {
    jq -n --arg state "$STATE" '{sandbox: {state_dir: ($state + "/flmbox"),
        runtime: {platform: "systrap"}, images: {registries: {"localhost:5000": {
        mirrors: [{endpoint: "http://localhost:5000"}]}}}}}'
}

service_stop() {
    local name="$1" mode="${2:-stop}" pid signal=TERM owner
    local privilege=(command)
    [[ -f "$STATE/$name.pid" ]] || return 0
    pid="$(cat "$STATE/$name.pid")"
    [[ "$pid" =~ ^[0-9]+$ ]] || return 1
    owner="$(ps -p "$pid" -o uid= 2>/dev/null | tr -d ' ')" || owner=""
    if [[ -z "$owner" ]]; then rm -f "$STATE/$name.pid"; return 0; fi
    if [[ "$owner" != "$EUID" ]]; then privilege=(sudo); fi
    [[ "$(ps -ww -p "$pid" -o args=)" == *"$STATE/"* ]] || {
        echo "Refusing to stop process outside fixture: $pid" >&2; return 1
    }
    if [[ "$mode" == crash ]]; then signal=KILL; fi
    "${privilege[@]}" kill -"$signal" "$pid" 2>/dev/null || true
    for _ in $(seq 1 100); do
        if ! "${privilege[@]}" kill -0 "$pid" 2>/dev/null || [[ "$(ps -p "$pid" -o stat=)" == Z* ]]; then
            rm -f "$STATE/$name.pid"
            return 0
        fi
        sleep 0.1
    done
    "${privilege[@]}" kill -KILL "$pid"
    echo "Service did not terminate promptly: $name ($pid)" >&2
    return 1
}

service_start() {
    local name="$1" binary="$2" config="$3" volume_root="$4"
    [[ -x "$binary" && "$binary" == /* ]] || { echo "Expected executable: $binary" >&2; return 1; }
    [[ ! -f "$STATE/$name.pid" ]] || { echo "Service already recorded: $name" >&2; return 1; }
    (
        cd "$STATE" || exit 1
        nohup env FLAME_HOME="$STATE/home" FLAME_VOLUME_ROOT="$volume_root" \
            FLAME_SOCKET_DIR="$STATE/shim" RUST_LOG=info \
            "$binary" --config "$config" </dev/null >> "$STATE/logs/$name.log" 2>&1 &
        echo "$!" > "$STATE/$name.pid"
    )
}

manager_start() {
    cluster_config "${2:-lifecycle}" > "$STATE/cluster.yaml"
    service_start session-manager "$1" "$STATE/cluster.yaml" "$STATE/runtime-volumes"
}

worker_start() {
    [[ "$(uname -s)" == Linux && "$EUID" == 0 ]] || { echo 'Worker acceptance requires Linux root' >&2; return 1; }
    if [[ "${2:-host}" == transfers ]]; then
        command -v runsc
        sandbox_config > "$STATE/flame-sandbox.yaml"
    fi
    service_start executor-manager "$1" "$STATE/cluster.yaml" "$STATE/runtime-volumes"
}

cache_start() {
    local binary="$1" name="$2" port="$3" pid
    [[ "$name" == a || "$name" == b ]] || return 2
    jq --arg state "$STATE" --arg port "$port" --arg name "$name" '
        . + {cache: {endpoint: ("grpcs://127.0.0.1:" + $port), advertise: "127.0.0.1",
        storage: ("fs://" + $state + "/cache-objects-" + $name),
        volumes: {nfs: ("unix://" + $state + "/node-proxy.sock")},
        gc: {interval: "1s"}, tls: .cluster.tls}}' "$STATE/cluster.yaml" > "$STATE/cache-$name.yaml"
    service_start "object-cache-$name" "$binary" "$STATE/cache-$name.yaml" "$STATE/runtime-volumes/foc-$name"
    pid="$(cat "$STATE/object-cache-$name.pid")"
    for _ in $(seq 1 40); do
        kill -0 "$pid" || return 1
        # The child shell expands its positional port argument.
        # shellcheck disable=SC2016
        if timeout 1 bash -c 'exec 3<>/dev/tcp/127.0.0.1/"$1"' bash "$port" 2>/dev/null; then return 0; fi
        sleep 1
    done
    echo "Cache $name did not become ready" >&2
    return 1
}

client_config() {
    jq -n --arg state "$STATE" '{"current-context": "fixture", contexts: [{name: "fixture",
        cluster: {endpoint: "https://127.0.0.1:18080", tls: {ca_file: ($state + "/certs/ca.crt")}},
        cache: {endpoint: "grpcs://127.0.0.1:19090", tls: {ca_file: ($state + "/certs/ca.crt")}}}]}' \
        > "$STATE/client.yaml"
}

rust_test() {
    FLAME_STORAGE_E2E_CONFIG="$STATE/client.yaml" FLAME_STORAGE_E2E_VOLUME="$2" \
        FLAME_STORAGE_E2E_FILES="$3" timeout 120 "$1" --ignored --nocapture \
        > "$STATE/logs/rust-volume-files.log" 2>&1
}

run_transfers() {
    [[ "$(uname -s)" == Linux && "$EUID" == 0 ]] || { echo 'Transfers require Linux root' >&2; return 1; }
    [[ ! -f "$HOME/.flame/flame.yaml" ]] || { echo 'Use a disposable fixture user' >&2; return 1; }
    local arguments=("$@")
    while (( $# )); do
        case "$1" in
            --state) STATE="$2" ;;
            --sandbox-image) [[ "$2" == localhost:5000/*@sha256:* ]] || return 1 ;;
            --binary|--cache|--worker|--sandbox|--rust-test) [[ -x "$2" ]] || return 1 ;;
            *) echo "Unknown transfer argument: $1" >&2; return 2 ;;
        esac
        shift 2
    done
    [[ -S "$STATE/socket/csi.sock" ]] || { echo 'Run fixture setup first' >&2; return 1; }
    export FLAME_STORAGE_E2E_DIR="$STATE" FLAME_ENDPOINT=https://127.0.0.1:18080
    export FLAME_CACHE_ENDPOINT=grpcs://127.0.0.1:19090 FLAME_CA_FILE="$STATE/certs/ca.crt"
    "${FLAME_STORAGE_PYTHON:-python3}" "$ROOT/ci/storage/src/transfers.py" "${arguments[@]}"
}
