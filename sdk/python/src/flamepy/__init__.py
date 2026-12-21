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

# ruff: noqa: E402, I001
# isort: skip_file

# Import proto module first to ensure types_pb2 is loaded before frontend_pb2
from flamepy import proto  # noqa: F401

# The domain submodules (agent, app, serving, util) are imported on first use:
# serving pulls in fastapi and the others the SDK clients, and a worker that
# imports only what it needs starts faster.
import importlib

_LAZY_SUBMODULES = ("agent", "app", "serving", "util")


def __getattr__(name):
    if name in _LAZY_SUBMODULES:
        return importlib.import_module(f"{__name__}.{name}")
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def __dir__():
    return sorted(set(globals()) | set(_LAZY_SUBMODULES))


# Export all core classes/types at top level
from .core import (  # Type aliases; Constants; Enums; Exception classes; Data classes; Context and utility classes; Client functions; Client classes; Service constants; Service context classes; Service base classes; Service functions
    DEFAULT_FLAME_APP_TEMPLATE,
    DEFAULT_FLAME_CONF,
    DEFAULT_LIST_LIMITATION,
    FLAME_INSTANCE_ENDPOINT,
    Application,
    ApplicationAttributes,
    ApplicationContext,
    ApplicationID,
    ApplicationSchema,
    ApplicationState,
    CommonData,
    Connection,
    Event,
    FlameContext,
    FlameError,
    FlameErrorCode,
    FlamePackage,
    FlameService,
    Message,
    ObjectRef,
    Ref,
    ValueRef,
    ResourceRequirement,
    VolumeAttributes,
    VolumeFilter,
    VolumeState,
    Volume,
    VolumeMount,
    Session,
    SessionAttributes,
    SessionContext,
    SessionID,
    SessionState,
    Shim,
    Task,
    TaskContext,
    TaskFuture,
    TaskID,
    TaskInformer,
    TaskOption,
    TaskOptions,
    TaskInput,
    TaskOutput,
    TaskState,
    ApplicationFilter,
    SessionFilter,
    NodeFilter,
    ExecutorFilter,
    TaskFilter,
    Page,
    Paging,
    TaskWatcher,
    create_volume,
    get_volume,
    list_volumes,
    delete_volume,
    close_session,
    delete_session,
    resume_session,
    suspend_session,
    connect,
    create_session,
    get_application,
    get_object,
    get_session,
    list_applications,
    list_executors,
    list_nodes,
    list_sessions,
    open_session,
    put_object,
    register_application,
    run,
    unregister_application,
)

__version__ = "0.8.0rc2"

__all__ = [
    "Volume",
    "VolumeAttributes",
    "VolumeFilter",
    "VolumeState",
    "create_volume",
    "get_volume",
    "list_volumes",
    "delete_volume",
    # Type aliases
    "TaskID",
    "SessionID",
    "ApplicationID",
    "Message",
    "TaskInput",
    "TaskOutput",
    "CommonData",
    # Constants
    "DEFAULT_FLAME_CONF",
    "DEFAULT_FLAME_APP_TEMPLATE",
    "DEFAULT_LIST_LIMITATION",
    # Enums
    "SessionState",
    "TaskState",
    "ApplicationFilter",
    "SessionFilter",
    "NodeFilter",
    "ExecutorFilter",
    "TaskFilter",
    "Page",
    "Paging",
    "ApplicationState",
    "FlameErrorCode",
    "Shim",
    # Exception classes
    "FlameError",
    # Data classes
    "Event",
    "ResourceRequirement",
    "VolumeMount",
    "SessionAttributes",
    "ApplicationSchema",
    "ApplicationAttributes",
    "Task",
    "TaskOption",
    "TaskOptions",
    "Application",
    "FlamePackage",
    # Context and utility classes
    "TaskInformer",
    "FlameContext",
    # Client functions
    "connect",
    "create_session",
    "open_session",
    "register_application",
    "unregister_application",
    "list_applications",
    "list_executors",
    "list_nodes",
    "get_application",
    "list_sessions",
    "get_session",
    "close_session",
    "delete_session",
    "resume_session",
    "suspend_session",
    # Client classes
    "Connection",
    "Session",
    "TaskFuture",
    "TaskWatcher",
    # Service constants
    "FLAME_INSTANCE_ENDPOINT",
    # Service context classes
    "ApplicationContext",
    "SessionContext",
    "TaskContext",
    # Service base classes
    "FlameService",
    # Service functions
    "run",
    # Cache classes
    "ObjectRef",
    "Ref",
    "ValueRef",
    # Cache functions
    "get_object",
    "put_object",
    # Submodules
    "agent",
    "app",
    "serving",
    "util",
]
