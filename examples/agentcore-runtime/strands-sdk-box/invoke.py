#!/usr/bin/env python3
"""Invoke the deployed Strands Box Runtime with a stable session ID."""

from __future__ import annotations

import argparse
import json
import re
import time
import uuid
from pathlib import Path

import boto3
from botocore.exceptions import ClientError

HERE = Path(__file__).resolve().parent
SESSION_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{32,99}$")


def session_id(value: str) -> str:
    if not SESSION_ID.fullmatch(value):
        raise argparse.ArgumentTypeError(
            "session ID must be 33-100 ASCII letters, digits, underscores, or hyphens"
        )
    return value


def invoke_with_retry(client, *, config: dict, session: str, prompt: str):
    deadline = time.monotonic() + 120
    delay = 2
    while True:
        try:
            return client.invoke_agent_runtime(
                agentRuntimeArn=config["runtime_arn"],
                qualifier=config["endpoint_name"],
                runtimeSessionId=session,
                payload=json.dumps({"prompt": prompt}).encode(),
            )
        except ClientError as error:
            if (
                error.response["Error"]["Code"] != "ConflictException"
                or time.monotonic() >= deadline
            ):
                raise
            print(
                f"Runtime session {session} is still transitioning; retrying...",
            )
            time.sleep(delay)
            delay = min(delay * 2, 10)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prompt")
    parser.add_argument("--session", default=str(uuid.uuid4()), type=session_id)
    args = parser.parse_args()
    config = json.loads((HERE / "runtime_config.json").read_text(encoding="utf-8"))
    client = boto3.client("bedrock-agentcore", region_name=config["region"])
    response = invoke_with_retry(
        client,
        config=config,
        session=args.session,
        prompt=args.prompt,
    )
    body = response["response"].read()
    print(body.decode("utf-8"))
    print(f"Session: {args.session}")


if __name__ == "__main__":
    main()
