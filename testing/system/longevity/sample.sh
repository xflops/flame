#!/usr/bin/env bash
# Run inside one service container. Count its processes, including workers
# retained between bursts, without requiring ps or counting this shell.
set -euo pipefail
shopt -s nullglob
rss=0
fds=0
processes=0
procfs=${1:-/proc}
for proc in "$procfs"/[0-9]*; do
    [[ "$proc" != "$procfs/$$" ]] || continue
    # Short-lived children can exit during sampling.
    if ! status=$(< "$proc/status"); then
        [[ ! -d "$proc" ]] && continue
        exit 1
    fi
    if [[ "$status" =~ VmRSS:[[:space:]]+([0-9]+) ]]; then
        rss=$((rss + BASH_REMATCH[1]))
    fi
    descriptors=("$proc"/fd/*)
    fds=$((fds + ${#descriptors[@]}))
    processes=$((processes + 1))
done
(( rss > 0 && fds > 0 && processes > 0 ))
echo "$rss $fds $processes"
