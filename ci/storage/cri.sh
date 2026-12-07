#!/usr/bin/env bash
# Sourced by e2e.sh; keep CRI cleanup scoped to this fixture's journals.

install_crictl() {
    local arch checksum archive
    case "$(uname -m)" in
        x86_64)
            arch=amd64
            checksum=2e141e5b22cb189c40365a11807d69b76b9b3caced89fac2f4ec879408ce2177 ;;
        aarch64|arm64)
            arch=arm64
            checksum=519071de89b64c43e2a1661bb5489c6c3fd5e9e5fcef75e50e542b0c891f1118 ;;
        *) echo 'Unsupported Linux architecture for crictl' >&2; return 1 ;;
    esac
    mkdir -p "$STATE/bin"
    archive="$STATE/bin/crictl.tar.gz"
    # Digests are the official kubernetes-sigs/cri-tools v1.35.0 release assets.
    curl --fail --location --retry 2 --connect-timeout 10 --max-time 120 \
        "https://github.com/kubernetes-sigs/cri-tools/releases/download/v1.35.0/crictl-v1.35.0-linux-$arch.tar.gz" \
        --output "$archive"
    printf '%s  %s\n' "$checksum" "$archive" | sha256sum --check
    tar -xzf "$archive" -C "$STATE/bin" crictl
    "$STATE/bin/crictl" --version
}

cri_pods() {
    sudo timeout 35 "$STATE/bin/crictl" \
        --runtime-endpoint unix:///run/containerd/containerd.sock --timeout 30s \
        pods --output json \
        --label io.xflops.flame.managed-by=executor-manager \
        --label "io.xflops.flame.executor-id=$1"
}

cleanup_cri() {
    local journal executor pods sandbox operation remaining
    local journals=()
    for journal in "$STATE/runtime-volumes/cri/journals/"*.json; do
        [[ -f "$journal" ]] || continue
        # Validate every journal before allowing any cleanup side effect.
        sudo cat "$journal" | jq -e 'type == "array"' >/dev/null
        journals+=("$journal")
    done
    [[ ${#journals[@]} -gt 0 ]] || return 0
    [[ -x "$STATE/bin/crictl" ]] || {
        echo 'Cannot clean CRI publications without fixture crictl' >&2
        return 1
    }
    for journal in "${journals[@]}"; do
        executor="$(basename "$journal" .json)"
        pods="$(cri_pods "$executor")"
        remaining="$(jq -r --arg executor "$executor" '
            .items | if type != "array" then error("invalid CRI pod list") else . end |
            .[] | select(.labels["io.xflops.flame.managed-by"] == "executor-manager" and
                .labels["io.xflops.flame.executor-id"] == $executor) | .id' <<< "$pods")"
        while IFS= read -r sandbox; do
            [[ -n "$sandbox" ]] || continue
            for operation in stopp rmp; do
                if ! sudo timeout 35 "$STATE/bin/crictl" \
                    --runtime-endpoint unix:///run/containerd/containerd.sock --timeout 30s \
                    "$operation" "$sandbox"; then
                    # The executor can disappear concurrently. Confirm absence;
                    # never ignore a failed operation on a remaining consumer.
                    pods="$(cri_pods "$executor")"
                    jq -e --arg id "$sandbox" '.items | if type != "array" then
                        error("invalid CRI pod list") else all(.[]; .id != $id) end' \
                        <<< "$pods" >/dev/null
                fi
            done
        done <<< "$remaining"
    done
}
