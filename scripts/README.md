# Installing Flame

The shared installers at `https://xflops.io/flame/` default to GitHub's latest stable release.
Use `FLAME_VERSION` to select a full release tag from v0.8 onward, including patch releases and
release candidates. The `--version` option overrides the environment. The special tag `latest`
selects the rolling build of `main`. If the latest stable release predates v0.8, select a supported tag.

```shell
curl -fsSL https://xflops.io/flame/setup.sh | sudo FLAME_VERSION=v0.8.0-rc1 sh
curl -fsSL https://xflops.io/flame/sdk.sh | FLAME_VERSION=v0.8.0-rc1 sh
```

See the [installation design](../docs/designs/RFE683-script-install/FS.md).

| Script | Use it to |
|---|---|
| `setup.sh` | install a head or worker node, including `flmctl`, `flmping`, `flmexec`, `flmbench` and `flmmcp` |
| `sdk.sh` | install the client: `flmctl`, `flmping`, `flmexec`, `flmbench`, `flmmcp` and the Python SDK `flamepy` |
| `build.sh` | build the release package from a source tree |

The `flmmcp` binary serves Flame sandbox tools over MCP stdio. Both installers also support older v0.8 archives without this binary.

## A cluster

```shell
# the head node: the session manager
curl -fsSL https://xflops.io/flame/setup.sh | sudo sh

# each worker: the executor manager and the object cache (set FLAME_ENDPOINT to the head's address)
curl -fsSL https://xflops.io/flame/setup.sh | sudo FLAME_ENDPOINT=http://HEAD:8080 sh -s -- --join

# one machine: both (the two runs share one prefix and one config, so the second one needs --force)
curl -fsSL https://xflops.io/flame/setup.sh | sudo sh
curl -fsSL https://xflops.io/flame/setup.sh | sudo sh -s -- --join --force
```

Everything after `sh -s --` goes to the script. `setup.sh` downloads its release, verifies its `.sha256`,
installs it to `/usr/local/flame`, and enables the systemd units. If anything it would write
already exists it asks whether to overwrite (it reads the answer from the terminal, so it works when piped
from curl; with no terminal it stops with an error and changes nothing); `--force` replaces an existing
installation without asking, restarting its units.

Systemd installs require `logrotate` to be installed before running `setup.sh`
(for example, `sudo apt-get install logrotate` on Ubuntu). Keep the distribution's
`logrotate.timer` or cron job enabled; the installer writes the policy but does
not change the system-wide rotation schedule. `--no-systemd` needs neither
logrotate nor access to system configuration directories.

Daemon output is appended to `<prefix>/logs/*.log`. The installer writes a
prefix-specific rule under `/etc/logrotate.d/flame-<prefix-checksum>` with daily
rotation, `maxsize 100M`, seven retained rotations, compression, and
`copytruncate` so services keep writing without restarting. The newest rotated
file stays uncompressed until the next rotation. The size threshold is checked
when the distribution runs logrotate, so it is not a hard disk usage cap. Use a
more frequent system logrotate schedule if logs can grow rapidly. Copytruncate
can lose lines written between copying and truncation. Head and worker installs
at the same prefix share one rule. `FLAME_LOGROTATE_DIR` overrides the policy
directory; `FLAME_LOGROTATE` selects the logrotate executable.

Flame also writes dated `<component>-<hostname>.YYYY-MM-DD` files. Its logger
retains at most seven files per component and hostname, independently of
systemd and logrotate, and prunes older files when opening a log file.

`setup.sh` generates `<prefix>/conf/flame-cluster.yaml` from `FLAME_*` settings, read from the
environment and from a `.env` file in the current directory (the environment wins), with these defaults:

| Setting | Default |
|---|---|
| `FLAME_CLUSTER_NAME` | `flame` |
| `FLAME_ENDPOINT` | `http://127.0.0.1:8080` |
| `FLAME_RESREQ` | `cpu=1,mem=2g` |
| `FLAME_POLICIES` | `priority drf das` |
| `FLAME_SHIMS` | `host` |
| `FLAME_MAX_EXECUTORS` | `128` |
| `FLAME_SYSTEM_RESOURCE` | unset; e.g. `cpu=2,mem=4g` holds that much back from executors for system daemons |
| `FLAME_CACHE_ENDPOINT` | `grpc://127.0.0.1:9090` |
| `FLAME_CACHE_ADVERTISE` | `lo` |
| `FLAME_CACHE_STORAGE` | `<prefix>/data/cache` |

The generated config omits `cluster.storage`, using `$FLAME_HOME/data/`
(`<prefix>/data/`). Set `cluster.storage` in that file to use a custom directory.

For a real cluster set at least `FLAME_ENDPOINT` (the head's address), `FLAME_CACHE_ENDPOINT` and
`FLAME_CACHE_ADVERTISE` (the worker's interface), or edit the file afterwards; the site administrator owns
the cluster configuration, which has many more settings than these.

An explicit cache advertise IP or interface selector also restricts the cache
listener to that address, using the port of `cache.endpoint`. The generated
`lo` default suits local clients; select the worker's reachable interface for
remote clients. Runtime `cache.advertise` overrides `FLAME_CACHE_ADVERTISE`.
When neither advertise setting is supplied, wildcard listening remains even
with automatic private-address advertisement. Full URLs (including numeric IP
hosts), `IP:port` values, and DNS addresses also keep wildcard listening unless
the raw value matches an interface selector. Check the cache startup log for
its bind and advertised addresses.

| Option | Meaning |
|---|---|
| `--join` | install a worker (the executor manager and the object cache) instead of the head node |
| `--prefix DIR` | installation directory (default `/usr/local/flame`) |
| `--package DIR\|FILE\|URL` | install this package (a directory, a `.tar.gz`, or the URL of one) instead of downloading |
| `--version TAG` | the release to install (`FLAME_VERSION` is the same) |
| `--python-version V` | the Python versions to install `flamepy` for (repeatable; default 3.11 to 3.14) |
| `--no-systemd` | do not write units or log rotation rules, or start anything (containers, image builds) |
| `--force` | replace an installation that is already there without asking (without it, `setup.sh` asks, and stops when there is no terminal) |

`FLAME_BASE_URL` points at a mirror of the release assets. Anyone who can reach the head's port can join a
worker to it through the configuration you write, so restrict it with a firewall.

## Removing Flame

There is no uninstall script; removing Flame is stopping its services and deleting its files. On a node
installed by `setup.sh` (use the `--prefix` you installed with, `/usr/local/flame` by default):

```shell
# stop and remove the services (the ones the node has; a head node has only the session manager)
sudo systemctl disable --now flame-executor-manager flame-object-cache flame-session-manager
sudo rm -f /etc/systemd/system/flame-executor-manager.service \
           /etc/systemd/system/flame-object-cache.service \
           /etc/systemd/system/flame-session-manager.service
sudo systemctl daemon-reload

# remove this prefix's log rotation rule (adjust the prefix if installed elsewhere)
prefix_checksum=$(printf '%s' /usr/local/flame | cksum | awk '{print $1}')
sudo rm -f "/etc/logrotate.d/flame-$prefix_checksum"

# keep a copy of what you want first: data/ (sessions, the cache), conf/ and logs/ are in the prefix
sudo cp -R /usr/local/flame/conf /usr/local/flame/data ~/flame-backup     # optional
sudo rm -rf /usr/local/flame
```

A client installed by `sdk.sh` is its prefix: `rm -rf ~/.flame` (this also deletes your `flame.yaml`).

## A client

```shell
curl -fsSL https://xflops.io/flame/sdk.sh | sh
source ~/.flame/sbin/flmenv.sh
```

It downloads the release's package archive (the one `setup.sh` installs), verifies it, and installs from it the client tools and `uv` (to `<prefix>/bin`), the wheel (kept in `<prefix>/wheels`), `sbin/flmenv.sh` (rendered from the package's template), the examples (to `<prefix>/examples`) and `flamepy` (the wheel in the package; its dependencies come from PyPI) for every Python version
requested (`--python-version`, repeatable; default 3.11 to 3.14, those that exist) to `~/.flame`
(`--prefix`, `--version`; `--force` replaces an existing client without asking, as for `setup.sh`). `source ~/.flame/sbin/flmenv.sh`
selects the `flamepy` that matches your `python3`. It writes `<prefix>/flame.yaml` only when `FLAME_ENDPOINT` (and optionally `FLAME_CACHE_ENDPOINT`) is set, in the
environment or in `./.env`, and has no defaults: without it, no configuration is written, and the site administrator gives users a `~/.flame/flame.yaml`,

```yaml
current-context: flame
contexts:
  - name: flame
    cluster:
      endpoint: "http://HEAD:8080"
    cache:
      endpoint: "grpc://WORKER:9090"
```

or, for the tools other than `flmctl` and for `flamepy`, export `FLAME_ENDPOINT` and
`FLAME_CACHE_ENDPOINT`. Flame never guesses an endpoint: without a configuration the tools and the SDK
fail with a message that says what to do.

## From a source tree

```shell
scripts/build.sh --output dist          # builds everything: dist/package, the archive, the tools
dist/package/sbin/setup.sh              # the package carries its own setup.sh and sdk.sh
dist/package/sbin/setup.sh --join
dist/package/sbin/sdk.sh
```

`make package`, `make install` and `make install-dev` wrap these. `build.sh` needs `cargo` and `uv`.
The release publishes `flame-<tag>-linux-<amd64|arm64>.tar.gz` and the client tools
(`<tool>-<tag>-linux-<arch>`, also published on their own), each with a `.sha256`.

## The latest build of main

Every push to `main` replaces the `latest` prerelease (`.github/workflows/latest-release.yaml`) with the package
and standalone `flmctl` admin binary built from that commit, for the same two architectures and with the same checksums, next to the
`latest` images built from the same push. It is a prerelease, not GitHub's "Latest" release, so the plain
`setup.sh` still installs the newest stable release; ask for this one by name:

```shell
curl -fsSL https://xflops.io/flame/setup.sh | sudo sh -s -- --version latest
```

`FLAME_VERSION=latest` (upper case) in the environment or in `./.env` does the same, for `sdk.sh` too. `sudo` drops
the environment, so pass it with `sudo -E` or `sudo FLAME_VERSION=latest sh`, and unset it afterwards: while it is
set, every `setup.sh` and `sdk.sh` run installs this build.

The release notes name the commit. The workflow publishes nothing else: PyPI, crates.io and the hosted scripts
only change with a real release.

The archive still contains every binary, including `flmping`, `flmexec`, `flmbench`, and `flmmcp`.
`sdk.sh` installs these client tools and `flmctl` from the archive; it does not download
standalone tool assets. `setup.sh` installs `flmctl`, `flmping`, `flmexec`, `flmbench`, and `flmmcp`
on both head and worker nodes, alongside the node services from the same archive.
Workers also receive `flmping-service` and `flmexec-service`. Standalone `flmctl` lets administrators
download the admin CLI without installing the SDK or a cluster node.

## Tests

```shell
cd scripts/tests && python3 -m unittest discover -s . -p 'test_*.py'
```

The scripts are POSIX `sh`; `scripts/inline.sh DIR` writes the self-contained `setup.sh` and `sdk.sh` that
are hosted (`lib/common.sh` and `flmenv.sh.in` inlined), and the tests run against both forms.
