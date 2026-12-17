"""
Copyright 2025 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
"""

import hashlib
import os
import random
import string
from dataclasses import dataclass, field
from datetime import datetime
from enum import IntEnum
from pathlib import Path
from typing import Any, Dict, Generic, Iterator, List, Mapping, Optional, Sequence, Set, TypeVar, Union, overload

import yaml

# Type aliases
TaskID = str
SessionID = str
ApplicationID = str
Message = bytes
TaskInput = Message
TaskOutput = Message
CommonData = Message


# Constants
DEFAULT_FLAME_CONF = "flame.yaml"
DEFAULT_FLAME_APP_TEMPLATE = "flmrun"


def missing_config_message(what: str, key: str, env: str) -> str:
    """The error for a cluster setting that is configured nowhere: Flame never guesses an endpoint."""
    path = Path.home() / ".flame" / DEFAULT_FLAME_CONF
    return f'no Flame {what} configured: {key} is not set in {path} and {env} is not set.\nCreate {path}:\n  current-context: flame\n  contexts:\n    - name: flame\n      cluster:\n        endpoint: "http://<head>:8080"\n      cache:\n        endpoint: "grpc://<worker>:9090"\nor export {env}.'


class SessionState(IntEnum):
    """Session state enumeration."""

    OPEN = 0
    CLOSED = 1
    SUSPENDING = 2
    SUSPENDED = 3


class TaskState(IntEnum):
    """Task state enumeration."""

    PENDING = 0
    RUNNING = 1
    SUCCEED = 2
    FAILED = 3
    CANCELLED = 4


@dataclass
class TaskOptions:
    """Extensible options for one task; affinity is its first field."""

    affinity: Set[bytes] = field(default_factory=set)

    def __post_init__(self) -> None:
        if any(not isinstance(key, bytes) for key in self.affinity):
            raise TypeError("TaskOptions.affinity must contain bytes values")


# Compatibility alias; the task-creation parameter itself is named ``option``.
TaskOption = TaskOptions


class ApplicationState(IntEnum):
    """Application state enumeration."""

    ENABLED = 0
    DISABLED = 1


class Shim(IntEnum):
    """Shim type enumeration."""

    HOST = 0
    WASM = 1
    CRI = 3


class FlameErrorCode(IntEnum):
    """Flame error code enumeration."""

    INVALID_CONFIG = 0
    INVALID_STATE = 1
    INVALID_ARGUMENT = 2
    INTERNAL = 3
    ALREADY_EXISTS = 4
    NOT_FOUND = 5


class FlameError(Exception):
    """Flame SDK error exception."""

    def __init__(self, code: FlameErrorCode, message: str):
        self.code = code
        self.message = message
        super().__init__(f"{message} (code: {code})")


DEFAULT_LIST_LIMITATION = 100


T = TypeVar("T")


@dataclass(frozen=True)
class Paging:
    """Effective list bounds and filtered total; requests ignore total."""

    limit: int = 0
    number: int = 0
    total: Optional[int] = None


@dataclass
class ApplicationFilter:
    """Reusable exact list filters with optional numbered paging."""

    names: List[str] = field(default_factory=list)
    state: Optional[ApplicationState] = None
    paging: Optional[Paging] = None


@dataclass
class SessionFilter:
    """Reusable exact list filters with optional numbered paging."""

    ids: List[SessionID] = field(default_factory=list)
    application: Optional[str] = None
    state: Optional[SessionState] = None
    paging: Optional[Paging] = None


@dataclass
class NodeFilter:
    """Reusable exact list filters with optional numbered paging."""

    names: List[str] = field(default_factory=list)
    state: Optional[int] = None
    paging: Optional[Paging] = None


@dataclass
class ExecutorFilter:
    """Reusable exact list filters with optional numbered paging."""

    ids: List[str] = field(default_factory=list)
    node: Optional[str] = None
    application: Optional[str] = None
    session_id: Optional[SessionID] = None
    state: Optional[int] = None
    paging: Optional[Paging] = None


@dataclass
class TaskFilter:
    """Reusable exact list filters with optional numbered paging."""

    ids: List[int] = field(default_factory=list)
    states: List[TaskState] = field(default_factory=list)
    paging: Optional[Paging] = None


@dataclass
class Page(Sequence[T], Generic[T]):
    """One list page. Sequence access applies to items; paging retains counts."""

    items: List[T]
    paging: Paging

    def __len__(self) -> int:
        return len(self.items)

    @overload
    def __getitem__(self, index: int) -> T: ...

    @overload
    def __getitem__(self, index: slice) -> List[T]: ...

    def __getitem__(self, index: Union[int, slice]) -> Union[T, List[T]]:
        return self.items[index]

    def __iter__(self) -> Iterator[T]:
        return iter(self.items)


@dataclass
class Event:
    """Event for a task."""

    code: int
    message: Optional[str] = None
    creation_time: datetime = None


@dataclass
class ResourceRequirement:
    """Resource requirements for a session."""

    cpu: int = 0
    memory: int = 0
    gpu: int = 0

    @classmethod
    def from_string(cls, s: str) -> "ResourceRequirement":
        """Parse resource requirements from string format: cpu=N,mem=SIZE,gpu=N"""
        if not s.strip():
            raise ValueError("resource requirement cannot be empty")

        cpu = 0
        memory = 0
        gpu = 0
        for part in s.split(","):
            part = part.strip()
            if not part:
                raise ValueError(f"invalid empty resource requirement entry in {s!r}")

            key, sep, value = part.partition("=")
            if not sep or "=" in value:
                raise ValueError(f"invalid resource requirement entry {part!r}, expected key=value")

            key = key.strip().lower()
            value = value.strip()
            if not value:
                raise ValueError(f"missing value for resource requirement key {key!r}")

            if key == "cpu":
                cpu = int(value)
            elif key in ("mem", "memory"):
                memory = cls._parse_memory(value)
            elif key == "gpu":
                gpu = int(value)
            else:
                raise ValueError(f"unknown resource requirement key {key!r}")
        return cls(cpu=cpu, memory=memory, gpu=gpu)

    @staticmethod
    def _parse_memory(s: str) -> int:
        """Parse memory string like '16g' into bytes."""
        s = s.lower().strip()
        if not s:
            return 0
        multipliers = {
            "k": 1024,
            "kb": 1024,
            "ki": 1024,
            "kib": 1024,
            "m": 1024**2,
            "mb": 1024**2,
            "mi": 1024**2,
            "mib": 1024**2,
            "g": 1024**3,
            "gb": 1024**3,
            "gi": 1024**3,
            "gib": 1024**3,
            "t": 1024**4,
            "tb": 1024**4,
            "ti": 1024**4,
            "tib": 1024**4,
            "p": 1024**5,
            "pb": 1024**5,
            "pi": 1024**5,
            "pib": 1024**5,
        }
        for suffix, multiplier in sorted(multipliers.items(), key=lambda item: len(item[0]), reverse=True):
            if s.endswith(suffix):
                return int(s[: -len(suffix)]) * multiplier
        return int(s)


class VolumeState(IntEnum):
    """Volume provisioning/deletion is asynchronous; accepted is not ready."""

    PROVISIONING = 0
    READY = 1
    DELETING = 2
    FAILED = 3


@dataclass(frozen=True)
class VolumeAttributes:
    """Volume creation options; parameters is reserved for experimental features, not CSI settings."""

    name: str
    driver: str = ""
    parameters: Dict[str, str] = field(default_factory=dict)
    capacity_bytes: Optional[int] = None
    read_only: bool = False


@dataclass
class VolumeFilter:
    names: List[str] = field(default_factory=list)
    paging: Optional[Paging] = None


@dataclass(frozen=True)
class VolumeMount:
    """A named volume mount; source is populated by the worker for service contexts."""

    mount_path: str
    read_only: bool = False
    source: Optional[str] = None


_VOLUME_NAME_CASE_MAP = str.maketrans("ABCDEFGHIJKLMNOPQRSTUVWXYZ", "abcdefghijklmnopqrstuvwxyz")


def _normalize_volume_mounts(volumes: Mapping[str, T]) -> Dict[str, T]:
    """Copy mount maps with ASCII case-insensitive names and reject aliases."""
    canonical = {}
    for name, mount in volumes.items():
        if not isinstance(name, str):
            raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "volume names must be strings")
        normalized = name.translate(_VOLUME_NAME_CASE_MAP)
        if normalized in canonical:
            raise FlameError(FlameErrorCode.INVALID_ARGUMENT, f"duplicate volume name after normalization: {normalized}")
        canonical[normalized] = mount
    return canonical


@dataclass
class SessionAttributes:
    """Attributes for creating a session."""

    application: str
    id: Optional[str] = None
    common_data: Any = None
    tokens: Dict[str, str] = field(default_factory=dict, repr=False)
    min_instances: int = 0
    max_instances: Optional[int] = None
    batch_size: int = 1
    resreq: Optional[ResourceRequirement] = None
    volumes: Dict[str, VolumeMount] = field(default_factory=dict)
    recoverable: bool = True

    def __post_init__(self) -> None:
        self.volumes = _normalize_volume_mounts(self.volumes)


@dataclass
class ApplicationSchema:
    """Attributes for an application schema."""

    input: Optional[str] = None
    output: Optional[str] = None
    common_data: Optional[str] = None


@dataclass
class ApplicationAttributes:
    """Attributes for an application."""

    shim: Optional[Shim] = None
    image: Optional[str] = None
    description: Optional[str] = None
    labels: Optional[List[str]] = None
    command: Optional[str] = None
    arguments: Optional[List[str]] = None
    environments: Optional[Dict[str, str]] = None
    working_directory: Optional[str] = None
    max_instances: Optional[int] = None
    delay_release: Optional[int] = None
    schema: Optional[ApplicationSchema] = None
    url: Optional[str] = None
    installer: Optional[str] = None


@dataclass
class Task:
    """Represents a computing task."""

    id: TaskID
    session_id: SessionID
    state: TaskState
    creation_time: datetime
    input: Any = None
    output: Any = None
    affinity: Set[bytes] = field(default_factory=set)
    completion_time: Optional[datetime] = None
    events: Optional[List[Event]] = None

    def is_completed(self) -> bool:
        """Check if the task is completed."""
        return self.state in (TaskState.SUCCEED, TaskState.FAILED, TaskState.CANCELLED)

    def is_failed(self) -> bool:
        """Check if the task is failed."""
        return self.state == TaskState.FAILED

    def is_cancelled(self) -> bool:
        """Check if the task was cancelled."""
        return self.state == TaskState.CANCELLED


@dataclass
class Application:
    """Represents a distributed application."""

    id: ApplicationID
    name: str
    state: ApplicationState
    creation_time: datetime
    shim: Optional[Shim] = None
    image: Optional[str] = None
    description: Optional[str] = None
    labels: Optional[List[str]] = None
    command: Optional[str] = None
    arguments: Optional[List[str]] = None
    environments: Optional[Dict[str, str]] = None
    working_directory: Optional[str] = None
    max_instances: Optional[int] = None
    delay_release: Optional[int] = None
    schema: Optional[ApplicationSchema] = None
    url: Optional[str] = None
    installer: Optional[str] = None


class TaskInformer:
    """Interface for task updates."""

    def on_update(self, task: Task) -> None:
        """Called when a task is updated."""
        pass

    def on_error(self, error: FlameError) -> None:
        """Called when an error occurs."""
        pass


def short_name(prefix: str, length: int = 6) -> str:
    """Generate a short name with a prefix."""
    alphabet = string.ascii_letters + string.digits
    sn = "".join(random.SystemRandom().choice(alphabet) for _ in range(length))
    return f"{prefix}-{sn}"


@dataclass
class FlamePackage:
    """Package configuration for Flame applications.

    Attributes:
        storage: The URL specifying where the application package should be persisted.
    """

    storage: str


@dataclass
class FlameClientTls:
    """Client TLS configuration for connecting to Flame services.

    Attributes:
        ca_file: Path to CA certificate for server verification.
                 For self-signed certificates, this must point to the CA
                 certificate that signed the server certificate.
        cert_file: Path to the client certificate chain (PEM).
        key_file: Path to the matching private key (PEM).
        ca_data: Standard base64-encoded PEM CA certificates, instead of ca_file.
        cert_data: Standard base64-encoded PEM client chain, instead of cert_file.
        key_data: Standard base64-encoded PEM private key, instead of key_file.
                  A client identity needs both a certificate and matching key,
                  with either a file or inline source for each credential.

    Note:
        To disable TLS for development, use http:// instead of https://
        in the endpoint URL.
    """

    ca_file: Optional[str] = None
    cert_file: Optional[str] = None
    key_file: Optional[str] = None
    ca_data: Optional[str] = field(default=None, repr=False)
    cert_data: Optional[str] = field(default=None, repr=False)
    key_data: Optional[str] = field(default=None, repr=False)

    def validate_identity(self) -> None:
        """Validate sources and identity completeness without opening credential files."""
        for name in ("ca", "cert", "key"):
            file = getattr(self, f"{name}_file")
            data = getattr(self, f"{name}_data")
            for suffix, value in (("file", file), ("data", data)):
                if value is not None and not isinstance(value, str):
                    raise ValueError(f"TLS {name}_{suffix} must be a string")
                if value == "":
                    raise ValueError(f"TLS {name}_{suffix} must not be empty")
            if file is not None and data is not None:
                raise ValueError(f"TLS {name}_file and {name}_data must not be configured together")
        certificate = self.cert_file is not None or self.cert_data is not None
        key = self.key_file is not None or self.key_data is not None
        if certificate != key:
            raise ValueError("TLS client certificate (cert_file or cert_data) and private key (key_file or key_data) must be configured together")

    def fingerprint(self) -> str:
        """Identify credential sources without exposing inline secrets in pool keys."""
        digest = hashlib.sha256()
        for name in ("ca_file", "cert_file", "key_file", "ca_data", "cert_data", "key_data"):
            value = getattr(self, name)
            if value is None:
                digest.update(b"\x00")
            elif isinstance(value, str):
                encoded = value.encode("utf-8", "surrogatepass")
                digest.update(b"\x01" + len(encoded).to_bytes(8, "big") + encoded)
            else:
                # Plaintext endpoints ignore TLS settings. Secure endpoints
                # reject invalid field types in validate_identity before use.
                digest.update(b"\x02")
        return digest.hexdigest()


@dataclass
class FlameClientCache:
    """Cache configuration for the client.

    Attributes:
        endpoint: Cache endpoint URL. Use ``grpc://`` or ``grpcs://`` for a
            direct connection, ``grpc-proxy://`` for a plaintext gRPC proxy,
            or ``grpcs-proxy://`` for a TLS gRPC proxy
            while routing object references by the owning cache target.
        tls: TLS configuration for cache (optional, separate from cluster TLS).
        storage: Local storage path for cache (optional).
    """

    endpoint: Optional[str] = None
    tls: Optional[FlameClientTls] = None
    storage: Optional[str] = None


@dataclass
class FlameClusterConfig:
    """Cluster configuration within a context.

    Attributes:
        endpoint: Cluster endpoint URL (e.g., "https://flame-session-manager:8080").
        tls: TLS configuration for cluster connection (optional).
    """

    endpoint: str = ""
    tls: Optional[FlameClientTls] = None


class FlameContext:
    """Flame configuration.

    Reads configuration from ~/.flame/flame.yaml with the following structure:

    ```yaml
    current-context: flame
    contexts:
      - name: flame
        cluster:
          endpoint: "https://flame-session-manager:8080"
          tls:
            ca_file: "/etc/flame/certs/ca.crt"
        cache:
          endpoint: "grpcs://flame-object-cache:9090"
          tls:
            ca_file: "/etc/flame/certs/cache-ca.crt"
            cert_file: "/etc/flame/certs/client.crt"
            key_file: "/etc/flame/certs/client.key"
        package:
          storage: "file:///var/lib/flame/packages"
    ```

    The optional ``app`` field selects an application template and defaults to
    ``"flmrun"`` when omitted.
    """

    _endpoint = None
    _cluster_tls = None
    _cache = None
    _cache_tls = None
    _package = None
    _app = None

    def __init__(self):
        self._app = DEFAULT_FLAME_APP_TEMPLATE

        home = Path.home()
        config_file = home / ".flame" / DEFAULT_FLAME_CONF
        if config_file.exists():
            with open(config_file, "r") as f:
                try:
                    config = yaml.safe_load(f)
                except yaml.YAMLError as error:
                    mark = getattr(error, "problem_mark", None)
                    location = f" at line {mark.line + 1}, column {mark.column + 1}" if mark is not None else ""
                    raise FlameError(FlameErrorCode.INVALID_CONFIG, f"invalid YAML in {config_file}{location}") from None
                if not isinstance(config, dict):
                    raise FlameError(FlameErrorCode.INVALID_CONFIG, "Flame configuration must be a mapping")
                current_context = config.get("current-context")
                if current_context is None:
                    raise FlameError(FlameErrorCode.INVALID_CONFIG, "current-context is not set")

                for ctx in config.get("contexts", []):
                    if current_context == ctx["name"]:
                        # Parse cluster configuration
                        cluster_config = ctx.get("cluster", {})
                        self._endpoint = cluster_config.get("endpoint")

                        # Parse cluster TLS configuration
                        cluster_tls = cluster_config.get("tls")
                        if cluster_tls is not None:
                            if not isinstance(cluster_tls, dict):
                                raise FlameError(FlameErrorCode.INVALID_CONFIG, "cluster TLS configuration must be a mapping")
                            self._cluster_tls = FlameClientTls(
                                ca_file=cluster_tls.get("ca_file"),
                                cert_file=cluster_tls.get("cert_file"),
                                key_file=cluster_tls.get("key_file"),
                                ca_data=cluster_tls.get("ca_data"),
                                cert_data=cluster_tls.get("cert_data"),
                                key_data=cluster_tls.get("key_data"),
                            )

                        # Parse cache configuration
                        cache_config = ctx.get("cache")
                        if cache_config is not None:
                            cache_tls = cache_config.get("tls")
                            if cache_tls is not None:
                                if not isinstance(cache_tls, dict):
                                    raise FlameError(FlameErrorCode.INVALID_CONFIG, "cache TLS configuration must be a mapping")
                                self._cache_tls = FlameClientTls(
                                    ca_file=cache_tls.get("ca_file"),
                                    cert_file=cache_tls.get("cert_file"),
                                    key_file=cache_tls.get("key_file"),
                                    ca_data=cache_tls.get("ca_data"),
                                    cert_data=cache_tls.get("cert_data"),
                                    key_data=cache_tls.get("key_data"),
                                )
                            self._cache = FlameClientCache(
                                endpoint=cache_config.get("endpoint"),
                                tls=self._cache_tls,
                                storage=cache_config.get("storage"),
                            )

                        # Parse package configuration if present
                        package_config = ctx.get("package")
                        if package_config is not None:
                            storage = package_config.get("storage")
                            if storage is not None:
                                self._package = FlamePackage(storage=storage)

                        # Parse the application template if present.
                        self._app = ctx.get("app", DEFAULT_FLAME_APP_TEMPLATE)
                        break
                else:
                    raise FlameError(FlameErrorCode.INVALID_CONFIG, f"context <{current_context}> not found")

        # Endpoint settings override YAML; TLS file settings fill missing sources.
        # This also supports contexts configured entirely through the environment.
        self._apply_env_overrides()

    def _apply_env_overrides(self):
        """Override endpoints and fill missing TLS credentials from the environment.

        This method handles:
        1. Overriding endpoints and filling credentials with neither source configured
        2. Building context entirely from env vars when no config file exists

        Environment variables:
        - FLAME_ENDPOINT: Cluster endpoint URL
        - FLAME_CACHE_ENDPOINT: Cache endpoint URL
        - FLAME_CACHE_STORAGE: Cache storage path
        - FLAME_CA_FILE: CA certificate file for TLS (applies to both cluster and cache)
        - FLAME_CERT_FILE: Client certificate chain (applies to both cluster and cache)
        - FLAME_KEY_FILE: Client private key (applies to both cluster and cache)
        """
        # Handle FLAME_CA_FILE first so TLS config is ready for cache
        ca_file = os.getenv("FLAME_CA_FILE")
        if ca_file is not None:
            # Set CA file for cluster TLS
            if self._cluster_tls is None:
                self._cluster_tls = FlameClientTls(ca_file=ca_file)
            elif self._cluster_tls.ca_file is None and self._cluster_tls.ca_data is None:
                self._cluster_tls.ca_file = ca_file
            # Set CA file for cache TLS
            if self._cache_tls is None:
                self._cache_tls = FlameClientTls(ca_file=ca_file)
            elif self._cache_tls.ca_file is None and self._cache_tls.ca_data is None:
                self._cache_tls.ca_file = ca_file

        cert_file = os.getenv("FLAME_CERT_FILE")
        key_file = os.getenv("FLAME_KEY_FILE")
        if cert_file is not None or key_file is not None:
            if self._cluster_tls is None:
                self._cluster_tls = FlameClientTls()
            if self._cache_tls is None:
                self._cache_tls = FlameClientTls()
            if cert_file is not None:
                if self._cluster_tls.cert_file is None and self._cluster_tls.cert_data is None:
                    self._cluster_tls.cert_file = cert_file
                if self._cache_tls.cert_file is None and self._cache_tls.cert_data is None:
                    self._cache_tls.cert_file = cert_file
            if key_file is not None:
                if self._cluster_tls.key_file is None and self._cluster_tls.key_data is None:
                    self._cluster_tls.key_file = key_file
                if self._cache_tls.key_file is None and self._cache_tls.key_data is None:
                    self._cache_tls.key_file = key_file

        # Override/set endpoint
        endpoint = os.getenv("FLAME_ENDPOINT")
        if endpoint is not None:
            self._endpoint = endpoint

        # Override/set cache endpoint
        cache_endpoint = os.getenv("FLAME_CACHE_ENDPOINT")
        if cache_endpoint is not None:
            if self._cache is None:
                self._cache = FlameClientCache(endpoint=cache_endpoint, tls=self._cache_tls)
            else:
                self._cache.endpoint = cache_endpoint
                # Ensure TLS is set if we have it
                if self._cache.tls is None and self._cache_tls is not None:
                    self._cache.tls = self._cache_tls

        # Override/set cache storage
        cache_storage = os.getenv("FLAME_CACHE_STORAGE")
        if cache_storage is not None:
            if self._cache is None:
                self._cache = FlameClientCache(storage=cache_storage, tls=self._cache_tls)
            else:
                self._cache.storage = cache_storage

        # Ensure cache has TLS config if we have one and cache exists
        if self._cache is not None and self._cache.tls is None and self._cache_tls is not None:
            self._cache.tls = self._cache_tls

    @property
    def endpoint(self) -> str:
        """Get the Flame cluster endpoint.

        There is no default: an endpoint that is neither in ``flame.yaml`` nor in ``FLAME_ENDPOINT`` is an
        error that says how to configure it.
        """
        if self._endpoint is None:
            raise FlameError(
                FlameErrorCode.INVALID_CONFIG,
                missing_config_message("cluster", "cluster.endpoint", "FLAME_ENDPOINT"),
            )
        return self._endpoint

    @property
    def tls(self) -> Optional[FlameClientTls]:
        """Get the cluster TLS configuration."""
        return self._cluster_tls

    @property
    def package(self) -> Optional[FlamePackage]:
        """Get the package configuration."""
        return self._package

    @property
    def cache(self) -> Optional[FlameClientCache]:
        """Get the cache configuration, or None when there is none (there is no default cache)."""
        return self._cache

    @property
    def cache_endpoint(self) -> str:
        """Get the cache endpoint (legacy property for backward compatibility).

        There is no default: an endpoint that is neither in ``flame.yaml`` nor in
        ``FLAME_CACHE_ENDPOINT`` is an error that says how to configure it.
        """
        if self._cache is None or self._cache.endpoint is None:
            raise FlameError(
                FlameErrorCode.INVALID_CONFIG,
                missing_config_message("cache", "cache.endpoint", "FLAME_CACHE_ENDPOINT"),
            )
        return self._cache.endpoint

    @property
    def cache_tls(self) -> Optional[FlameClientTls]:
        """Get the cache TLS configuration."""
        return self._cache_tls

    @property
    def app(self) -> str:
        """Get the application template name."""
        return self._app
