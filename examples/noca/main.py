"""
Copyright 2026 The Flame Authors.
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

import argparse
import json
import secrets
from enum import StrEnum
from pathlib import Path, PurePosixPath
from threading import Lock

import uvicorn
from fastapi import Depends, FastAPI, Header, HTTPException
from fastapi.responses import JSONResponse
from flamepy import FlameError
from flamepy.agent import Sandbox
from pydantic import BaseModel, Field

# Executed by Python inside flmbox. All paths and file content travel as data.
FILE_SCRIPT = """
import json, sys
from pathlib import Path

request = json.load(sys.stdin)
path = Path(request["path"])
action = request["action"]
encoding = request["encoding"] or "utf-8"
if action == "read":
    sys.stdout.write(path.read_text(encoding=encoding))
elif action == "write":
    path.write_text(request["content"], encoding=encoding)
    sys.stdout.write(f"File written successfully: {path}")
elif action == "exists":
    sys.stdout.write(str(path.exists()))
elif action == "is-directory":
    sys.stdout.write(str(path.is_dir()))
"""


class Command(BaseModel):
    command: str = Field(min_length=1)
    timeout: float = Field(default=300, gt=0, allow_inf_nan=False)
    working_directory: str | None = None


class FileAction(StrEnum):
    READ = "read"
    WRITE = "write"
    EXISTS = "exists"
    IS_DIRECTORY = "is-directory"


class FileRequest(BaseModel):
    path: str = Field(min_length=1)
    content: str | None = None
    encoding: str | None = "utf-8"


def create_app(sandbox: Sandbox, token: str) -> FastAPI:
    if not token or not token.isascii() or any(c.isspace() for c in token):
        raise ValueError("A nonempty ASCII bearer token without whitespace is required")

    def authenticate(authorization: str = Header(default="")):
        if not secrets.compare_digest(
            authorization.encode(), f"Bearer {token}".encode()
        ):
            raise HTTPException(401, "Invalid bearer token")

    app = FastAPI(dependencies=[Depends(authenticate)], openapi_url=None)
    lock = Lock()
    cwd = "/tmp"

    @app.exception_handler(FlameError)
    async def sandbox_error(request, exc):
        return JSONResponse(
            status_code=502, content={"detail": "Flame sandbox request failed"}
        )

    def response(result):
        return {
            "success": result.ok,
            "output": result.stdout_text(),
            "error": result.stderr_text() or None,
            "return_code": result.exit_code,
            "working_directory": cwd,
        }

    def change_directory(path):
        nonlocal cwd
        target = str(PurePosixPath(cwd) / path)
        result = sandbox.run("pwd -P", cwd=target, timeout=10)
        if not result.ok:
            raise HTTPException(400, "Invalid sandbox directory")
        cwd = result.stdout_text().removesuffix("\n")

    @app.post("/operation/state")
    def terminal_state():
        # NOCA revalidates the target before resuming an approved command.
        with lock:
            result = sandbox.run("pwd -P", cwd=cwd, timeout=10)
            if not result.ok:
                raise HTTPException(502, "Cannot verify sandbox directory")
            return response(result)

    @app.get("/command/working-directory")
    def get_directory():
        with lock:
            return {"working_directory": cwd}

    @app.post("/command/working-directory")
    def set_directory(path: str):
        with lock:
            change_directory(path)
            return {"working_directory": cwd}

    @app.post("/command/execute")
    def execute(request: Command):
        with lock:
            if request.working_directory:
                change_directory(request.working_directory)
            return response(
                sandbox.run(request.command, cwd=cwd, timeout=request.timeout)
            )

    @app.post("/file/{action}")
    def file_operation(action: FileAction, request: FileRequest):
        if action == FileAction.WRITE and request.content is None:
            raise HTTPException(422, "Missing file content")
        data = json.dumps({"action": action, **request.model_dump()}).encode()
        with lock:
            return response(
                sandbox.run_code(FILE_SCRIPT, cwd=cwd, input=data, timeout=30)
            )

    return app


def main():
    parser = argparse.ArgumentParser(
        description="NOCA terminal controller backed by Flame"
    )
    parser.add_argument("--cert", required=True)
    parser.add_argument("--key", required=True)
    parser.add_argument("--token-file", required=True, type=Path)
    parser.add_argument("--image", default="python:3.12-slim")
    parser.add_argument("--port", type=int, default=8002)
    args = parser.parse_args()
    token = args.token_file.read_text().strip()
    with Sandbox.create(image=args.image) as sandbox:
        print(f"Flame sandbox {sandbox.id}", flush=True)
        uvicorn.run(
            create_app(sandbox, token),
            host="127.0.0.1",
            port=args.port,
            ssl_certfile=args.cert,
            ssl_keyfile=args.key,
            access_log=False,
        )


if __name__ == "__main__":
    main()
