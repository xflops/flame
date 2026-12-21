# Flame MCP server

`flmmcp` runs locally over standard input and output. It exposes Flame sandbox
commands and file transfers as MCP tools. It opens no network listener.
Codex keeps its local terminal and can send selected work to the cluster.

## Connect Codex

Use a Flame cluster with `flmbox` enabled. Save the client configuration from
the Flame UI to `~/.flame/flame.yaml`. The Rust SDK uses the selected context,
including its TLS credentials and cache gateway. Keep credentials out of
prompts and plugin files.

If your client installation predates `flmmcp`, build from the repository root
with the Rust toolchain and `protoc` installed.

```sh
cargo install --locked --path flmmcp
flmmcp --version
```

Choose one registration method. For the Codex plugin with the Flame skill,
run these commands from the repository root with `flmmcp` on your PATH.

```sh
codex plugin marketplace add "$PWD/flmmcp"
codex plugin add flame@flame-examples
```

For just the MCP tools, register the binary directly.

```sh
codex mcp add flame -- flmmcp
```

Start a new Codex session. Other MCP clients can launch `flmmcp` as a stdio
command. Use `--image` to select an OCI image that provides the interpreters
you need. The default is `python:3.12-slim`.

## Try parallel tasks

> Use Flame to create a sandbox. Run `printf hello` in the shell. Submit
> `print(7**2)` and `print(11**2)` as two Python tasks before collecting
> either result. Check the exit codes, then close the sandbox.

Example output from a Codex app-server run, with the MCP envelopes omitted.

```text
create_sandbox   flmbox-VI5KWC
execute          hello    exit 0
submit           flmbox-VI5KWC/2
submit           flmbox-VI5KWC/3
get_result       49       exit 0
get_result       121      exit 0
close_sandbox    Sandbox closed
```

One server process uses one session at a time. The scheduler can place tasks
on different executors. Use a volume to share files, and give concurrent writers distinct
output paths.

| Tool | Behavior |
| --- | --- |
| `create_sandbox` | Create a non-recoverable session or reuse the one created by this server. |
| `open_sandbox` | Attach to an existing open `flmbox` session by `session_id`. Returns its ID, attachment status and mounts. |
| `execute` | Run `code` with `language` set to `shell` (default) or `python`. Return the result or a pending task ID after five seconds. |
| `submit` | Accept the same inputs and return a task ID without waiting for completion. |
| `get_result` | Pass `task_id` to wait up to five seconds. Poll again if pending. Reading a completed result consumes it. |
| `close_sandbox` | Close the active session for all clients and discard outstanding results. |

The optional command `timeout` defaults to 60 seconds of execution. A nonzero
`exit_code` is a command result. Each output stream is limited to 16 KiB of
input bytes and decoded as UTF-8 with replacement. Collect results before
reaching 64 outstanding tasks. After a forced shutdown, inspect the session
with `flmctl` and close it if needed.

## Reconnect to an existing sandbox

Ask Codex to call `open_sandbox` with the ID of an open `flmbox` session you
are authorized to use. For example, pass `{"session_id":"flmbox-VI5KWC"}`
with your own session ID. This uses the original image and mounts. It does
not recreate a closed or missing session, resume a suspended one, or restore
task handles from an earlier MCP process.

Reopening the same ID is safe. A request to switch to a different session
while one is active fails. On normal EOF, the server closes a session it
created and leaves a session it attached to open. An explicit `close_sandbox`
ends either kind of session, including for other clients.

Only grant this tool to clients you trust to execute code in existing
sandboxes accessible to your Flame credentials. Check the returned mounts
before running commands. File transfers always use the volume selected at
server startup, even if the attached session has different mounts.

## Exchange files

File transfers are disabled by default. For this example use direct MCP
registration in a fresh profile. Use a new volume name and an empty local
directory dedicated to files you intend to share.

```sh
flmctl create --volume codex-demo --capacity 1GiB
flmctl view --volume codex-demo
# Wait for Ready before proceeding.
mkdir -p "$HOME/flame-exchange"
printf 'hello from Codex\n' > "$HOME/flame-exchange/input.txt"
codex mcp add flame -- flmmcp --volume codex-demo --exchange "$HOME/flame-exchange"
```

> Use Flame to open a sandbox. Call upload_file with local input.txt and
> remote in.txt. Execute `tr a-z A-Z < /workspace/in.txt > /workspace/out.txt`.
> Download remote out.txt to local output.txt with download_file and close
> the sandbox.

```sh
cat "$HOME/flame-exchange/output.txt"
# HELLO FROM CODEX
```

`--volume` mounts the whole named volume read-write at `/workspace`.
`--exchange` lets the client read regular files and create new files in that
local directory. Both tools take a single local file name and a volume-relative
remote path. They refuse overwrites. The SDK checks file length and SHA-256.
Commands inside the sandbox can still change any writable file on the volume.
Use a dedicated volume and grant tool access only to trusted clients.

Closing a session preserves volume data. When you no longer need the demo
files, remove the registration with `codex mcp remove flame` and delete the
demo volume with `flmctl delete --volume codex-demo`. An idle executor can
retain the mount until Flame releases it. If deletion reports a mount in use,
wait for release and retry.
