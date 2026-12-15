#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

RELEASE="${RELEASE:-flame}"
NAMESPACE="${NAMESPACE:-flame-system}"
CHART_DIR="${CHART_DIR:-${ROOT_DIR}/charts/flame}"
IMAGE_REGISTRY="${IMAGE_REGISTRY:-xflops}"
IMAGE_TAG="${IMAGE_TAG:-ci}"
IMAGE_PULL_POLICY="${IMAGE_PULL_POLICY:-IfNotPresent}"
SESSION_MANAGER_STORAGE="${SESSION_MANAGER_STORAGE:-fs:///var/lib/flame/session}"
TIMEOUT="${TIMEOUT:-10m}"
FLMPING_TASKS="${FLMPING_TASKS:-3}"
APP_E2E_TASKS="${APP_E2E_TASKS:-3}"
PI_NUM_BATCHES="${PI_NUM_BATCHES:-2}"
PI_SAMPLES_PER_BATCH="${PI_SAMPLES_PER_BATCH:-1000}"
AUTO_DIAGNOSTICS="${AUTO_DIAGNOSTICS:-true}"

CERT_MANAGER_VERSION="${CERT_MANAGER_VERSION:-v1.21.3}"
ENVOY_GATEWAY_VERSION="${ENVOY_GATEWAY_VERSION:-v1.10.0}"
CERT_MANAGER_NAMESPACE="${CERT_MANAGER_NAMESPACE:-cert-manager}"
ENVOY_GATEWAY_NAMESPACE="${ENVOY_GATEWAY_NAMESPACE:-envoy-gateway-system}"
SESSION_NODE_PORT="${SESSION_NODE_PORT:-30080}"
CACHE_GATEWAY_NODE_PORT="${CACHE_GATEWAY_NODE_PORT:-30443}"
CACHE_GATEWAY_HOST="${CACHE_GATEWAY_HOST:-cache.flame.test}"

EXTERNAL_SESSION_SERVICE="${RELEASE}-session-external"
GATEWAY_CLASS="${RELEASE}-cache-e2e"
GATEWAY="${RELEASE}-cache"
ENVOY_PROXY="${RELEASE}-cache-nodeport"
CACHE_BOOTSTRAP_ROUTE="${RELEASE}-cache-bootstrap"
CACHE_OWNER_ROUTE="${RELEASE}-cache-owner"
CACHE_HOST_REWRITE_FILTER="${RELEASE}-cache-host-rewrite"
CACHE_BACKEND="${RELEASE}-cache-owner"
CACHE_SECURITY_POLICY="${RELEASE}-cache-owner"
CACHE_CLIENT_POLICY="${RELEASE}-cache-client-mtls"
CACHE_CA_SECRET="${RELEASE}-cache-ca"
CACHE_TLS_SECRET="${RELEASE}-cache-tls"
CACHE_CLIENT_CA_SECRET="${RELEASE}-cache-client-ca"
CACHE_CLIENT_TRUST_SECRET="${RELEASE}-cache-client-trust"
CACHE_CLIENT_TLS_SECRET="${RELEASE}-cache-client-tls"

EXTERNAL_ACCESS_TEMPLATE="${ROOT_DIR}/ci/k8s/external-access.yaml"
VM_CLIENT_CONFIG_TEMPLATE="${ROOT_DIR}/ci/k8s/flame-vm.yaml"
RENDERED_EXTERNAL_ACCESS="${TMPDIR:-/tmp}/flame-k8s-e2e-external-access.yaml"
CLIENT_POLICY_TEMPLATE="${ROOT_DIR}/ci/k8s/external-access-client-policy.yaml"
RENDERED_CLIENT_POLICY="${TMPDIR:-/tmp}/flame-k8s-e2e-client-policy.yaml"

CLIENT_ROOT=""

HELM_E2E_ARGS=(
    --set "global.imageRegistry=${IMAGE_REGISTRY}"
    --set "global.imageTag=${IMAGE_TAG}"
    --set "global.imagePullPolicy=${IMAGE_PULL_POLICY}"
    --set "cluster.storage=${SESSION_MANAGER_STORAGE}"
    --set "cluster.policies[0]=priority"
    --set "cluster.policies[1]=das"
    --set "cluster.executors.shims={host}"
    --set cluster.limits.node.maxExecutors=10
    --set sessionManager.persistence.enabled=false
    --set objectCache.persistence.enabled=false
)

log() {
    printf '[k8s-e2e] %s\n' "$*"
}

dump_debug() {
    log "Kubernetes resources"
    kubectl -n "$NAMESPACE" get all,pvc 2>/dev/null || true

    log "External access resources"
    kubectl get gatewayclass "$GATEWAY_CLASS" -o yaml 2>/dev/null || true
    kubectl -n "$NAMESPACE" get gateway,httproute,backend,securitypolicy,issuer,certificate -o wide 2>/dev/null || true
    kubectl -n "$NAMESPACE" describe gateway "$GATEWAY" 2>/dev/null || true

    log "cert-manager resources"
    kubectl get issuer,certificate,certificaterequest,order,challenge -A 2>/dev/null || true

    log "Recent events"
    kubectl -n "$NAMESPACE" get events --sort-by=.lastTimestamp 2>/dev/null || true

    for component in session-manager executor-manager; do
        log "Logs for component=${component}"
        kubectl -n "$NAMESPACE" logs -l "app.kubernetes.io/component=${component}" --all-containers --tail=500 2>/dev/null || true
    done
    log "Logs for container=object-cache"
    kubectl -n "$NAMESPACE" logs -l "app.kubernetes.io/component=executor-manager" -c object-cache --tail=500 2>/dev/null || true

    log "Envoy Gateway resources"
    kubectl -n "$ENVOY_GATEWAY_NAMESPACE" get all 2>/dev/null || true
    kubectl -n "$ENVOY_GATEWAY_NAMESPACE" logs deployment/envoy-gateway --all-containers --tail=500 2>/dev/null || true
    kubectl -n "$ENVOY_GATEWAY_NAMESPACE" logs \
        -l "gateway.envoyproxy.io/owning-gateway-name=${GATEWAY}" \
        --all-containers --tail=500 2>/dev/null || true
}

cleanup() {
    if [[ -n "$CLIENT_ROOT" && -d "$CLIENT_ROOT" ]]; then
        rm -rf -- "$CLIENT_ROOT"
    fi
    rm -f -- "$RENDERED_EXTERNAL_ACCESS" "$RENDERED_CLIENT_POLICY"
}

finish() {
    local rc=$?
    if [[ "$rc" -ne 0 && "$AUTO_DIAGNOSTICS" == "true" ]]; then
        dump_debug
    fi
    cleanup
    exit "$rc"
}

wait_rollout() {
    local kind="$1"
    local component="$2"

    log "Waiting for ${kind}/${component}"
    if [[ "$kind" == "daemonset" ]]; then
        local name generation desired
        name="$(kubectl -n "$NAMESPACE" get daemonset \
            -l "app.kubernetes.io/instance=${RELEASE},app.kubernetes.io/component=${component}" \
            -o 'jsonpath={.items[0].metadata.name}')"
        generation="$(kubectl -n "$NAMESPACE" get "daemonset/$name" -o 'jsonpath={.metadata.generation}')"
        # rollout status supports only RollingUpdate; FEM uses OnDelete.
        kubectl -n "$NAMESPACE" wait "daemonset/$name" \
            --for="jsonpath={.status.observedGeneration}=${generation}" --timeout="$TIMEOUT"
        desired="$(kubectl -n "$NAMESPACE" get "daemonset/$name" -o 'jsonpath={.status.desiredNumberScheduled}')"
        if [[ ! "$desired" =~ ^[1-9][0-9]*$ ]]; then
            log "DaemonSet/$name has no scheduled workers"
            return 1
        fi
        kubectl -n "$NAMESPACE" wait "daemonset/$name" \
            --for="jsonpath={.status.numberReady}=${desired}" --timeout="$TIMEOUT"
        return
    fi
    kubectl -n "$NAMESPACE" rollout status "$kind" \
        -l "app.kubernetes.io/instance=${RELEASE},app.kubernetes.io/component=${component}" \
        --timeout="$TIMEOUT"
}

wait_route_ready() {
    local route="$1"
    local deadline=$((SECONDS + 300))
    local accepted=""
    local resolved_refs=""

    while (( SECONDS < deadline )); do
        accepted="$(kubectl -n "$NAMESPACE" get httproute "$route" \
            -o 'jsonpath={.status.parents[0].conditions[?(@.type=="Accepted")].status}' 2>/dev/null || true)"
        resolved_refs="$(kubectl -n "$NAMESPACE" get httproute "$route" \
            -o 'jsonpath={.status.parents[0].conditions[?(@.type=="ResolvedRefs")].status}' 2>/dev/null || true)"
        if [[ "$accepted" == "True" && "$resolved_refs" == "True" ]]; then
            return 0
        fi
        sleep 2
    done

    log "HTTPRoute/${route} was not accepted with resolved references"
    kubectl -n "$NAMESPACE" get httproute "$route" -o yaml || true
    return 1
}

wait_backend_accepted() {
    local deadline=$((SECONDS + 300))
    local accepted=""

    while (( SECONDS < deadline )); do
        accepted="$(kubectl -n "$NAMESPACE" get backend "$CACHE_BACKEND" \
            -o 'jsonpath={.status.conditions[?(@.type=="Accepted")].status}' 2>/dev/null || true)"
        if [[ "$accepted" == "True" ]]; then
            return 0
        fi
        sleep 2
    done

    log "Backend/${CACHE_BACKEND} was not accepted"
    kubectl -n "$NAMESPACE" get backend "$CACHE_BACKEND" -o yaml || true
    return 1
}

wait_security_policy_accepted() {
    local deadline=$((SECONDS + 300))
    local accepted=""

    while (( SECONDS < deadline )); do
        accepted="$(kubectl -n "$NAMESPACE" get securitypolicy "$CACHE_SECURITY_POLICY" \
            -o 'jsonpath={.status.ancestors[0].conditions[?(@.type=="Accepted")].status}' 2>/dev/null || true)"
        if [[ "$accepted" == "True" ]]; then
            return 0
        fi
        sleep 2
    done

    log "SecurityPolicy/${CACHE_SECURITY_POLICY} was not accepted"
    kubectl -n "$NAMESPACE" get securitypolicy "$CACHE_SECURITY_POLICY" -o yaml || true
    return 1
}

wait_client_policy_accepted() {
    local deadline=$((SECONDS + 300))
    local accepted=""

    while (( SECONDS < deadline )); do
        accepted="$(kubectl -n "$NAMESPACE" get clienttrafficpolicy "$CACHE_CLIENT_POLICY" \
            -o 'jsonpath={.status.ancestors[0].conditions[?(@.type=="Accepted")].status}' 2>/dev/null || true)"
        if [[ "$accepted" == "True" ]]; then
            return 0
        fi
        sleep 2
    done

    log "ClientTrafficPolicy/${CACHE_CLIENT_POLICY} was not accepted"
    kubectl -n "$NAMESPACE" get clienttrafficpolicy "$CACHE_CLIENT_POLICY" -o yaml || true
    return 1
}

install_external_infrastructure() {
    log "Installing cert-manager ${CERT_MANAGER_VERSION}"
    helm upgrade --install cert-manager oci://quay.io/jetstack/charts/cert-manager \
        --version "$CERT_MANAGER_VERSION" \
        --namespace "$CERT_MANAGER_NAMESPACE" \
        --create-namespace \
        --set crds.enabled=true \
        --wait \
        --timeout "$TIMEOUT"

    log "Installing Envoy Gateway ${ENVOY_GATEWAY_VERSION}"
    helm upgrade --install envoy-gateway oci://docker.io/envoyproxy/gateway-helm \
        --version "$ENVOY_GATEWAY_VERSION" \
        --namespace "$ENVOY_GATEWAY_NAMESPACE" \
        --create-namespace \
        --set config.envoyGateway.extensionApis.enableBackend=true \
        --wait \
        --timeout "$TIMEOUT"
}

install_flame() {
    log "Uninstalling existing Flame release"
    helm uninstall "$RELEASE" --namespace "$NAMESPACE" --ignore-not-found \
        --wait --timeout "$TIMEOUT"

    log "Linting chart"
    helm lint "$CHART_DIR" "${HELM_E2E_ARGS[@]}" "$@"

    log "Rendering chart"
    helm template "$RELEASE" "$CHART_DIR" \
        --namespace "$NAMESPACE" \
        "${HELM_E2E_ARGS[@]}" \
        "$@" >"${TMPDIR:-/tmp}/flame-k8s-e2e-rendered.yaml"

    log "Installing chart into namespace ${NAMESPACE}"
    helm install "$RELEASE" "$CHART_DIR" \
        --namespace "$NAMESPACE" \
        --create-namespace \
        --wait \
        --timeout "$TIMEOUT" \
        "${HELM_E2E_ARGS[@]}" \
        "$@"

    wait_rollout deployment session-manager
    wait_rollout daemonset executor-manager
}

create_external_access() {
    local cache_service="$1"
    local session_frontend_port="$2"
    local cache_grpc_port="$3"
    local cache_target_expression=""
    local client_ca_file=""
    local host_ip=""
    local -a cache_host_ips=()

    # DaemonSet readiness can lag a worker restart; wait on the pods we will use.
    kubectl -n "$NAMESPACE" wait pod \
        -l "app.kubernetes.io/instance=${RELEASE},app.kubernetes.io/component=executor-manager" \
        --for=condition=Ready --timeout="$TIMEOUT"

    # Object refs carry the worker node address <host-ip>:<port>.
    mapfile -t cache_host_ips < <(kubectl -n "$NAMESPACE" get pod \
        -l "app.kubernetes.io/instance=${RELEASE},app.kubernetes.io/component=executor-manager" \
        -o json | jq -r \
        '.items[] | select(any(.status.conditions[]?; .type == "Ready" and .status == "True")) | .status.hostIP | select(. != null and . != "")' \
        | sort -u)
    if [[ "${#cache_host_ips[@]}" -eq 0 ]]; then
        log "No ready executor-manager pods with a host IP"
        return 1
    fi

    for host_ip in "${cache_host_ips[@]}"; do
        if [[ -n "$cache_target_expression" ]]; then
            cache_target_expression+=" || "
        fi
        cache_target_expression+="request.headers['x-flame-object-cache'] == '${host_ip}:${cache_grpc_port}'"
    done
    : "${cache_target_expression:?no executor-manager pods found}"

    export EXTERNAL_SESSION_SERVICE NAMESPACE RELEASE SESSION_NODE_PORT
    export CACHE_GATEWAY_NODE_PORT CACHE_GATEWAY_HOST GATEWAY_CLASS GATEWAY
    export ENVOY_PROXY CACHE_BOOTSTRAP_ROUTE CACHE_OWNER_ROUTE CACHE_BACKEND CACHE_HOST_REWRITE_FILTER
    export CACHE_SECURITY_POLICY CACHE_CLIENT_POLICY CACHE_CA_SECRET CACHE_TLS_SECRET
    export CACHE_CLIENT_CA_SECRET CACHE_CLIENT_TRUST_SECRET CACHE_CLIENT_TLS_SECRET
    export CACHE_SERVICE="$cache_service"
    export SESSION_FRONTEND_PORT="$session_frontend_port"
    export CACHE_GRPC_PORT="$cache_grpc_port"
    export CACHE_TARGET_EXPRESSION="$cache_target_expression"

    log "Creating CI-owned session NodePort and cache Gateway resources"
    envsubst '${EXTERNAL_SESSION_SERVICE} ${NAMESPACE} ${RELEASE} ${SESSION_FRONTEND_PORT} ${SESSION_NODE_PORT} ${CACHE_CA_SECRET} ${CACHE_TLS_SECRET} ${CACHE_CLIENT_CA_SECRET} ${CACHE_CLIENT_TRUST_SECRET} ${CACHE_CLIENT_TLS_SECRET} ${CACHE_CLIENT_POLICY} ${CACHE_GATEWAY_HOST} ${ENVOY_PROXY} ${CACHE_GATEWAY_NODE_PORT} ${GATEWAY_CLASS} ${GATEWAY} ${CACHE_BOOTSTRAP_ROUTE} ${CACHE_SERVICE} ${CACHE_GRPC_PORT} ${CACHE_BACKEND} ${CACHE_OWNER_ROUTE} ${CACHE_HOST_REWRITE_FILTER} ${CACHE_SECURITY_POLICY} ${CACHE_TARGET_EXPRESSION}' \
        <"$EXTERNAL_ACCESS_TEMPLATE" >"$RENDERED_EXTERNAL_ACCESS"
    kubectl apply -f "$RENDERED_EXTERNAL_ACCESS"

    kubectl -n "$NAMESPACE" wait \
        --for=condition=Ready "certificate/${RELEASE}-cache-client-ca" \
        --timeout="$TIMEOUT"
    client_ca_file="$(mktemp "${TMPDIR:-/tmp}/flame-cache-client-ca.XXXXXX")"
    kubectl -n "$NAMESPACE" get secret "$CACHE_CLIENT_CA_SECRET" \
        -o jsonpath='{.data.tls\.crt}' | base64 --decode >"$client_ca_file"
    kubectl -n "$NAMESPACE" create secret generic "$CACHE_CLIENT_TRUST_SECRET" \
        --from-file=ca.crt="$client_ca_file" --dry-run=client -o yaml \
        | kubectl apply -f -
    rm -f -- "$client_ca_file"

    # Create the policy only now: Envoy Gateway marks a policy whose trust secret does not exist yet
    # as Invalid and has not re-evaluated it when the secret appears.
    envsubst '${NAMESPACE} ${GATEWAY} ${CACHE_CLIENT_POLICY} ${CACHE_CLIENT_TRUST_SECRET}' \
        <"$CLIENT_POLICY_TEMPLATE" >"$RENDERED_CLIENT_POLICY"
    kubectl apply -f "$RENDERED_CLIENT_POLICY"

    kubectl -n "$NAMESPACE" wait \
        --for=condition=Ready "certificate/${RELEASE}-cache-server" \
        --timeout="$TIMEOUT"
    kubectl -n "$NAMESPACE" wait \
        --for=condition=Ready "certificate/${RELEASE}-cache-client" \
        --timeout="$TIMEOUT"
    kubectl -n "$NAMESPACE" wait \
        --for=condition=Programmed "gateway/${GATEWAY}" \
        --timeout="$TIMEOUT"
    wait_backend_accepted
    wait_route_ready "$CACHE_BOOTSTRAP_ROUTE"
    wait_route_ready "$CACHE_OWNER_ROUTE"
    wait_security_policy_accepted
    wait_client_policy_accepted

    # Confirm the generated Service has the fixed NodePort mapped by ci/k8s/kind.yaml.
    kubectl -n "$ENVOY_GATEWAY_NAMESPACE" get service \
        -l "gateway.envoyproxy.io/owning-gateway-namespace=${NAMESPACE},gateway.envoyproxy.io/owning-gateway-name=${GATEWAY}" \
        -o jsonpath="{.items[0].spec.ports[?(@.nodePort==${CACHE_GATEWAY_NODE_PORT})].nodePort}" \
        | grep -qx "${CACHE_GATEWAY_NODE_PORT}"

    # Referencing the internal Service above is intentional for bootstrap calls.
    # Object refs carry <node-ip>:<port> in x-flame-object-cache. The second route
    # rewrites the upstream host and restricts targets to current worker nodes.
}

configure_external_access() {
    local session_service=""
    local cache_service=""
    local session_frontend_port=""
    local cache_grpc_port=""

    session_service="$(kubectl -n "$NAMESPACE" get service \
        -l "app.kubernetes.io/instance=${RELEASE},app.kubernetes.io/component=session-manager" \
        -o jsonpath='{.items[0].metadata.name}')"
    cache_service="$(kubectl -n "$NAMESPACE" get service \
        -l "app.kubernetes.io/instance=${RELEASE},app.kubernetes.io/component=object-cache" \
        -o jsonpath='{.items[?(@.spec.clusterIP!="None")].metadata.name}')"
    session_frontend_port="$(kubectl -n "$NAMESPACE" get service "$session_service" \
        -o jsonpath='{.spec.ports[?(@.name=="frontend")].port}')"
    cache_grpc_port="$(kubectl -n "$NAMESPACE" get service "$cache_service" \
        -o jsonpath='{.spec.ports[?(@.name=="grpc")].port}')"
    : "${session_frontend_port:?missing frontend port on service ${session_service}}"
    : "${cache_grpc_port:?missing grpc port on service ${cache_service}}"

    create_external_access \
        "$cache_service" \
        "$session_frontend_port" \
        "$cache_grpc_port"
}

# install_host_client installs the client with the sdk.sh of the package the workflow unpacked (the
# package's own tools and flamepy, no download). FLAME_PACKAGE names another package directory.
install_host_client() {
    CLIENT_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/flame-k8s-e2e.XXXXXX")"
    local package="${FLAME_PACKAGE:-${ROOT_DIR}/flame-package/package}"

    log "Installing the Flame client with sdk.sh from ${package}"
    "${package}/sbin/sdk.sh" --prefix "${CLIENT_ROOT}/flame" --python-version 3.12

    export FLAME_HOME="${CLIENT_ROOT}/flame"
    export PYTHONPATH="${PYTHONPATH:-}"
    export LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}"
    # shellcheck disable=SC1091
    source "${FLAME_HOME}/sbin/flmenv.sh"
}

configure_host_client() {
    local ca_file="${CLIENT_ROOT}/cache-ca.crt"
    local client_ca_file="${CLIENT_ROOT}/cache-client-ca.crt"
    local cert_file="${CLIENT_ROOT}/cache-client.crt"
    local key_file="${CLIENT_ROOT}/cache-client.key"
    local config_dir="${CLIENT_ROOT}/home/.flame"
    local config_file="${config_dir}/flame.yaml"

    kubectl -n "$NAMESPACE" get secret "$CACHE_CA_SECRET" \
        -o jsonpath='{.data.tls\.crt}' | base64 --decode >"$ca_file"
    kubectl -n "$NAMESPACE" get secret "$CACHE_CLIENT_TLS_SECRET" \
        -o jsonpath='{.data.tls\.crt}' | base64 --decode >"$cert_file"
    kubectl -n "$NAMESPACE" get secret "$CACHE_CLIENT_CA_SECRET" \
        -o jsonpath='{.data.tls\.crt}' | base64 --decode >"$client_ca_file"
    (umask 077; kubectl -n "$NAMESPACE" get secret "$CACHE_CLIENT_TLS_SECRET" \
        -o jsonpath='{.data.tls\.key}' | base64 --decode >"$key_file")

    mkdir -p "$config_dir"
    export CACHE_CA_FILE="$ca_file"
    export CACHE_CERT_FILE="$cert_file"
    export CACHE_KEY_FILE="$key_file"
    export RELEASE SESSION_NODE_PORT CACHE_GATEWAY_HOST CACHE_GATEWAY_NODE_PORT
    envsubst '${RELEASE} ${SESSION_NODE_PORT} ${CACHE_GATEWAY_HOST} ${CACHE_GATEWAY_NODE_PORT} ${CACHE_CA_FILE} ${CACHE_CERT_FILE} ${CACHE_KEY_FILE}' \
        <"$VM_CLIENT_CONFIG_TEMPLATE" >"$config_file"

    export HOME="${CLIENT_ROOT}/home"
    export FLAME_ENDPOINT="http://127.0.0.1:${SESSION_NODE_PORT}"
    export FLAME_CACHE_ENDPOINT="grpcs-proxy://${CACHE_GATEWAY_HOST}:${CACHE_GATEWAY_NODE_PORT}"
    export FLAME_CA_FILE="$ca_file"
    export FLAME_CERT_FILE="$cert_file"
    export FLAME_KEY_FILE="$key_file"

    if ! grep -qwF "$CACHE_GATEWAY_HOST" /etc/hosts; then
        printf '127.0.0.1 %s\n' "$CACHE_GATEWAY_HOST" \
            | sudo --non-interactive tee -a /etc/hosts >/dev/null
    fi
}

verify_gateway_mtls() {
    local gateway_url="https://${CACHE_GATEWAY_HOST}:${CACHE_GATEWAY_NODE_PORT}/"

    if ! curl --silent --show-error --noproxy '*' --max-time 10 \
        --cacert "$FLAME_CA_FILE" --cert "$FLAME_CERT_FILE" \
        --key "$FLAME_KEY_FILE" --output /dev/null "$gateway_url"; then
        log "Gateway rejected the configured client certificate"
        return 1
    fi
    if curl --silent --show-error --noproxy '*' --max-time 10 \
        --cacert "$FLAME_CA_FILE" --output /dev/null "$gateway_url"; then
        log "Gateway accepted a connection without a client certificate"
        return 1
    fi
    if curl --silent --show-error --noproxy '*' --max-time 10 \
        --cacert "${CLIENT_ROOT}/cache-client-ca.crt" \
        --cert "$FLAME_CERT_FILE" --key "$FLAME_KEY_FILE" \
        --output /dev/null "$gateway_url"; then
        log "Gateway certificate was accepted with an unrelated CA"
        return 1
    fi
}

run_smoke_tests() {
    log "Running Flame smoke tests directly from the VM"
    verify_gateway_mtls
    flmctl --config "${HOME}/.flame/flame.yaml" list -a
    flmctl --config "${HOME}/.flame/flame.yaml" list -n
    flmping -t "$FLMPING_TASKS"
    PYTHONPATH="${ROOT_DIR}/testing/e2e/src:${PYTHONPATH:-}" python3 -m e2e.app \
        --name "${RELEASE}-app-e2e" \
        --tasks "$APP_E2E_TASKS" \
        --json

    pushd "${FLAME_HOME}/examples/pi/python" >/dev/null
    PI_NUM_BATCHES="$PI_NUM_BATCHES" \
        PI_SAMPLES_PER_BATCH="$PI_SAMPLES_PER_BATCH" \
        uv run --python "${FLAME_PYTHON_VERSION}" main.py
    popd >/dev/null
}

run_e2e_tests() {
    log "Running E2E tests directly from the VM"
    pushd "${ROOT_DIR}/testing/e2e" >/dev/null
    # flmbox runs inside the executor manager pods (runsc is in that image, not on
    # the VM), and the sandbox tests must run or fail here, never skip.
    PYTHONPATH="${ROOT_DIR}/testing/e2e/src:${PYTHONPATH}" \
        FLAME_LOG=DEBUG \
        FLAME_E2E_REQUIRE_SANDBOX=1 \
        FLAME_E2E_REMOTE_RUNSC=1 \
        uv run --python "${FLAME_PYTHON_VERSION}" --no-project \
        --with pytest \
        --with pytest-timeout \
        python -m pytest -vv --durations=0 \
        tests/{functional,negative}/test_app.py \
        tests/functional/test_flmexec.py \
        tests/{functional,negative}/test_sandbox.py \
        tests/{functional,negative}/test_serving.py
    popd >/dev/null
}

# Use a fresh client after each rollout so success requires persisted state.
check_upgrade_session() {
    timeout 180s python3 - "$1" "$2" <<'PYTHON'
import json
import sys

import flamepy

session_id, phase = sys.argv[1:]
if phase == "before":
    session = flamepy.create_session("flmexec", session_id=session_id, min_instances=1, max_instances=1)
else:
    session = flamepy.get_session(session_id)
    expected = 1 if phase == "upgrade" else 2
    assert session.succeed == expected and session.failed == 0, (session.succeed, session.failed)

request = {"language": "shell", "code": f"echo {phase}", "input": None, "runtime": None}
response = json.loads(session.submit(json.dumps(request).encode()).result(timeout=120))
assert bytes(response["data"]).decode().strip() == phase, response
if phase == "rollback":
    session.close()
PYTHON
}

run_upgrade_test() {
    local selector="app.kubernetes.io/instance=${RELEASE},app.kubernetes.io/component=session-manager"
    local session_id previous current phase
    session_id="upgrade-$(python3 -c 'import uuid; print(uuid.uuid4())')"
    kubectl -n "$NAMESPACE" get deployment -l "$selector" -o jsonpath='{.items[0].spec.strategy.type}' | grep -qx Recreate
    previous="$(kubectl -n "$NAMESPACE" get pods -l "$selector" -o jsonpath='{.items[0].metadata.uid}')"
    check_upgrade_session "$session_id" before
    for phase in upgrade rollback; do
        log "Checking session ${session_id} across Helm ${phase}"
        if [[ "$phase" == upgrade ]]; then
            # Change only the manager pod template, keeping the image and PVC.
            helm upgrade "$RELEASE" "$CHART_DIR" -n "$NAMESPACE" --reuse-values \
                --set-string 'sessionManager.extraEnv[0].name=FLAME_E2E_REVISION' \
                --set-string 'sessionManager.extraEnv[0].value=upgrade' \
                --wait --timeout "$TIMEOUT"
        else
            helm rollback "$RELEASE" 0 -n "$NAMESPACE" --wait --timeout "$TIMEOUT"
        fi
        wait_rollout deployment session-manager
        current="$(kubectl -n "$NAMESPACE" get pods -l "$selector" -o jsonpath='{.items[0].metadata.uid}')"
        if [[ -z "$current" || "$current" == "$previous" ]]; then
            log "Session manager was not replaced on ${phase}"
            return 1
        fi
        previous="$current"
        check_upgrade_session "$session_id" "$phase"
    done
}

run_vm_tests() {
    local suite="$1"

    install_host_client
    configure_host_client
    case "$suite" in
        smoke) run_smoke_tests ;;
        upgrade) run_upgrade_test ;;
        e2e) run_e2e_tests ;;
        all)
            run_smoke_tests
            run_e2e_tests
            ;;
    esac
}

usage() {
    cat <<'EOF'
Usage: ci/k8s/e2e.sh [command] [helm arguments]

Commands:
  install-infrastructure  Install cert-manager and Envoy Gateway.
  install-flame           Lint, render, and install Flame; accepts Helm arguments.
  configure-access        Configure session and cache access from the VM.
  run-smoke-tests         Run lightweight Flame client tests from the VM.
  run-upgrade-test        Exercise Helm upgrade and rollback with persistent session storage.
  run-e2e-tests           Run the App, flmexec, and sandbox E2E cases from the VM.
  diagnostics             Print Kubernetes and component diagnostics.
  all                     Run fresh install, access, smoke and E2E phases (default).
EOF
}

require_no_arguments() {
    local command="$1"
    shift
    if [[ "$#" -ne 0 ]]; then
        log "${command} does not accept additional arguments"
        usage
        return 2
    fi
}

COMMAND="${1:-all}"
case "$COMMAND" in
    -h | --help)
        usage
        exit 0
        ;;
    install-infrastructure | install-flame | configure-access | run-smoke-tests | run-upgrade-test | run-e2e-tests | diagnostics | all)
        if [[ "$#" -gt 0 ]]; then
            shift
        fi
        ;;
    -*)
        COMMAND="all"
        ;;
    *)
        log "Unknown command: ${COMMAND}"
        usage
        exit 2
        ;;
esac

trap finish EXIT

case "$COMMAND" in
    install-infrastructure)
        require_no_arguments "$COMMAND" "$@"
        install_external_infrastructure
        ;;
    install-flame)
        install_flame "$@"
        ;;
    configure-access)
        require_no_arguments "$COMMAND" "$@"
        command -v envsubst >/dev/null || { log "envsubst is required"; exit 1; }
        configure_external_access
        ;;
    run-smoke-tests)
        require_no_arguments "$COMMAND" "$@"
        command -v envsubst >/dev/null || { log "envsubst is required"; exit 1; }
        run_vm_tests smoke
        ;;
    run-upgrade-test)
        require_no_arguments "$COMMAND" "$@"
        # Preserve kubectl and Helm access when configure_host_client changes HOME.
        export KUBECONFIG="${KUBECONFIG:-$HOME/.kube/config}"
        run_vm_tests upgrade
        ;;
    run-e2e-tests)
        require_no_arguments "$COMMAND" "$@"
        command -v envsubst >/dev/null || { log "envsubst is required"; exit 1; }
        run_vm_tests e2e
        ;;
    diagnostics)
        require_no_arguments "$COMMAND" "$@"
        dump_debug
        ;;
    all)
        command -v envsubst >/dev/null || { log "envsubst is required"; exit 1; }
        install_external_infrastructure
        install_flame "$@"
        configure_external_access
        run_vm_tests all
        ;;
esac

log "Kubernetes e2e ${COMMAND} completed"
