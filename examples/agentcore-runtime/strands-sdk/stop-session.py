#!/usr/bin/env python3
"""Stop one Runtime session so durable recovery can be verified."""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import boto3

HERE = Path(__file__).resolve().parent


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("session")
    args = parser.parse_args()
    config = json.loads((HERE / "runtime_config.json").read_text(encoding="utf-8"))
    client = boto3.client("bedrock-agentcore", region_name=config["region"])
    client.stop_runtime_session(
        agentRuntimeArn=config["runtime_arn"],
        qualifier=config["endpoint_name"],
        runtimeSessionId=args.session,
    )
    print(f"Stop accepted for Runtime session {args.session}.")


if __name__ == "__main__":
    main()
