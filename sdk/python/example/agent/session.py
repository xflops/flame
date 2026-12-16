#!/usr/bin/env python3
"""
Example usage of the Flame Session API.
"""

from flamepy.agent import open_session


def main():
    with open_session(image="python:3.12-slim") as ssn:
        result = ssn.run_code("print(1 + 2)", language="python")
        print(result.stdout_text())

        other = open_session(ssn_id=ssn.id)
        print(other.run_code("print('ready')", language="python").stdout_text())

    with open_session(image="python:3.12-slim") as ssn:
        result = ssn.run_code("echo hello")
        print(result.stdout_text())


if __name__ == "__main__":
    main()
