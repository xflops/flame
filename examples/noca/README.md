# Use Flame as NOCA's terminal backend

Run a terminal task with the standalone [NVIDIA NOCA agent](https://github.com/NVIDIA/NOCA/tree/main/agent).
NOCA plans the work and asks for tool approvals. This example serves NOCA's
[terminal HTTP API](https://github.com/NVIDIA/NOCA/blob/main/controllers/docs/terminal.md)
on loopback and sends commands and file operations to one
`flamepy.agent.Sandbox` running under `flmbox`.

```text
NOCA agent
  ├─ terminal_use ── HTTPS ── Python controller ── Flame SDK ── flmbox
  ├─ browser_use ──────────── existing NOCA browser controller
  └─ computer_use ─────────── existing NOCA computer controller
```

The example targets one trusted agent per controller. It does not install a
Hermes-style plugin, replace OpenShell, or provision a desktop. When used with a desktop, the terminal
and desktop have separate filesystems. Choose tasks that only need the terminal.

## 1. Prepare the controller

Use Python 3.12+, uv, OpenSSL and a configured Flame client. The cluster needs
the `flmbox` application, gVisor (`runsc`) and access to `python:3.12-slim`.
The image must provide `/bin/sh` and `python3`. No GPU is required on Flame.

Run this example and the standalone agent on the same trusted machine in
the same network namespace. The listener binds to `127.0.0.1` only. A managed
NOCA sandbox has its own loopback interface.

From the Flame repository root, prepare a short-lived TLS certificate and a
private directory **outside** the checkout. Use OpenSSL 3 for `-addext`.

```sh
cd examples/noca
flmctl view -a flmbox
umask 077
export TLS_DIR="$(mktemp -d)"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
  -keyout "$TLS_DIR/key.pem" -out "$TLS_DIR/cert.pem" \
  -subj '/CN=localhost' -addext 'subjectAltName=IP:127.0.0.1'
openssl rand -hex 32 | tr -d '\n' > "$TLS_DIR/token"
echo "$TLS_DIR"
uv run python main.py --cert "$TLS_DIR/cert.pem" --key "$TLS_DIR/key.pem" \
  --token-file "$TLS_DIR/token"
```

This creates a fresh non-recoverable Flame sandbox. Keep the controller running.
The first command can take longer while the worker pulls the image.
Anyone with the token and local connectivity can run commands in this sandbox.
Keep credentials outside the sandbox and do not share the controller between users.

## 2. Verify the terminal

In a second shell, set `TLS_DIR` to the directory printed above. These two
requests write through the terminal and read through the file API.

```sh
terminal_request() {
  curl --fail-with-body --silent --show-error --cacert "$TLS_DIR/cert.pem" \
    -H "Authorization: Bearer $(cat "$TLS_DIR/token")" \
    -H 'Content-Type: application/json' --data "$2" "https://127.0.0.1:8002/$1"
}
terminal_request command/execute '{"command":"printf flame > marker.txt"}'
terminal_request file/read '{"path":"marker.txt"}'
```

The second response should contain `"output":"flame"`, `"return_code":0`
and `"working_directory":"/tmp"`.

## 3. Connect the standalone agent

Install the [standalone NOCA agent](https://github.com/NVIDIA/NOCA/tree/main/agent)
and create an `agent.toml` in a separate directory. This terminal-only example
uses DeepSeek Flash. Replace the two paths with the absolute paths printed
by the setup above. NOCA requires a token file without a trailing newline.

```toml
state_dir = "./agent-state"

[models.default]
model = "deepseek-flash"
base_url = "https://api.deepseek.com/v1"

[services]
base_host = "127.0.0.1"
computer_use_port = 8002
browser_port = 8002
terminal_use_url = "https://127.0.0.1:8002"
ca_file = "/absolute/path/to/cert.pem"
auth_token_file = "/absolute/path/to/token"
```

[NOCA validates all three URLs](https://github.com/NVIDIA/NOCA/blob/main/agent/src/noca_agent/config.py).
For this test all three point to the same loopback listener. Only terminal
routes are implemented. Desktop and browser requests will fail. This keeps
the test token local. To use real desktop and browser services, configure
their trusted endpoints and a shared CA bundle and bearer token instead.

Set `NOCA_AGENT_MODELS__DEFAULT__API_KEY` in the agent environment using your
secret manager. Keep the model key separate from the controller token.

From the standalone NOCA agent environment, use a fresh task ID for each run.

```sh
noca-agent --config agent.toml config --check
TASK_ID="flame-$(date +%s)"
noca-agent --config agent.toml run --task-id "$TASK_ID" \
  --mode sequential \
  --query 'Use only terminal_use. Run a synchronous command to write the numbers 1 through 10 to /tmp/values.txt, one per line. Run a second synchronous command to sum them with Python. Report the sum and the file path.'
```

Review each tool call before approving it. For each pending request, use
the same task ID and the request ID from NOCA's output.

```sh
noca-agent --config agent.toml respond --task-id "$TASK_ID" --request-id "$REQUEST_ID" --decision approve
noca-agent --config agent.toml resume --task-id "$TASK_ID"
```

## Example output

After the last approval, use `jq` to print the task status and NOCA's conclusion.

```sh
noca-agent --config agent.toml result --task-id "$TASK_ID" |
  jq -r '.data.status, .data.final.conclusion'
```

This excerpt comes from a DeepSeek Flash run on a CPU-only Flame executor.
The wording can vary. Look for `succeeded`, the file path and the sum **55**.

```text
succeeded
Requirement satisfied. Using only terminal_use, one synchronous Python command
wrote the integers 1 through 10, one per line, to /tmp/values.txt, and a second
synchronous Python command read and validated that file and printed the
observed sum, 55. Both commands exited with return code 0, …
Reported path: /tmp/values.txt; observed sum: 55.
```

To inspect the Flame session, use the sandbox ID printed by the controller
at startup.

```sh
flmctl view -s "$SANDBOX_ID"
```

The same run showed the following totals after an independent file read.

```text
Application:    flmbox
State:          Open
Resources:      cpu=1,mem=2Gi,gpu=0
Tasks:          0 pending, 0 running, 9 succeed, 0 failed
```

The two Python commands were part of one NOCA task. Flame also counted
directory checks, approval checks and the verification read as tasks, so
the total can vary.

Stop the controller with Ctrl+C to close the Flame sandbox. Its files are ephemeral.

## Scope and tests

- Supports synchronous `run`, `state` for approval checks, `get_cwd`, `set_cwd`, `read_file`, `write_file`,
  `exists` and `is_directory`. Requests are serialized. A nonzero process exit
  returns its exit code, stdout and stderr to the agent.
- Files and the explicitly selected working directory persist between calls.
  Each command gets a fresh shell. Use `set_cwd` or `working_directory` across
  calls. Shell-local `cd`, aliases and exports do not persist.
- Async operations, cancellation, terminal history and desktop file transfer
  are outside this example. Use small text files within flmbox output limits.
- Run `uv run python -m pytest -q` from this directory. Tests use a sandbox
  double and exercise the file helper in a temporary directory.
