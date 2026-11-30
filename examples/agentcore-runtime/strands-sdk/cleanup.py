#!/usr/bin/env python3
"""Delete resources created by deploy.py."""

from __future__ import annotations

import json
import time
from pathlib import Path

import boto3
from botocore.exceptions import ClientError

HERE = Path(__file__).resolve().parent
DELETE_TIMEOUT_SECONDS = 600
OWNER_TAG_KEY = "StashSampleOwner"


def require_description(resource: dict, expected: str, label: str) -> None:
    if resource.get("description") != expected:
        raise SystemExit(f"{label} is not owned by this sample checkout")


def require_role_owner(iam, role_name: str, expected: str) -> None:
    tags = {
        tag["Key"]: tag["Value"]
        for tag in iam.list_role_tags(RoleName=role_name).get("Tags", [])
    }
    if tags.get(OWNER_TAG_KEY) != expected:
        raise SystemExit(
            f"IAM role {role_name} is not owned by this sample checkout"
        )


def wait_endpoint_deleted(control, runtime_id: str, endpoint_name: str) -> None:
    deadline = time.monotonic() + DELETE_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        try:
            endpoint = control.get_agent_runtime_endpoint(
                agentRuntimeId=runtime_id,
                endpointName=endpoint_name,
            )
        except ClientError as error:
            if error.response["Error"]["Code"] == "ResourceNotFoundException":
                return
            raise
        print(
            f"Endpoint {endpoint_name}: "
            f"{endpoint.get('status', 'DELETING')}"
        )
        time.sleep(10)
    raise TimeoutError(f"Endpoint {endpoint_name} was not deleted")


def wait_runtime_deleted(control, runtime_id: str) -> None:
    deadline = time.monotonic() + DELETE_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        try:
            runtime = control.get_agent_runtime(agentRuntimeId=runtime_id)
        except ClientError as error:
            if error.response["Error"]["Code"] == "ResourceNotFoundException":
                return
            raise
        print(f"Runtime {runtime_id}: {runtime.get('status', 'DELETING')}")
        time.sleep(10)
    raise TimeoutError(f"Runtime {runtime_id} was not deleted")


def main() -> None:
    try:
        config = json.loads(
            (HERE / "runtime_config.json").read_text(encoding="utf-8")
        )
    except (FileNotFoundError, json.JSONDecodeError) as error:
        raise SystemExit("runtime_config.json is missing or invalid") from error

    session = boto3.Session(region_name=config["region"])
    control = session.client("bedrock-agentcore-control")
    runtime_id = config["runtime_id"]
    try:
        require_description(
            control.get_agent_runtime_endpoint(
                agentRuntimeId=runtime_id,
                endpointName=config["endpoint_name"],
            ),
            config["endpoint_description"],
            f"Runtime endpoint {config['endpoint_name']}",
        )
        control.delete_agent_runtime_endpoint(
            agentRuntimeId=runtime_id,
            endpointName=config["endpoint_name"],
        )
        wait_endpoint_deleted(control, runtime_id, config["endpoint_name"])
    except ClientError as error:
        if error.response["Error"]["Code"] != "ResourceNotFoundException":
            raise
    try:
        require_description(
            control.get_agent_runtime(agentRuntimeId=runtime_id),
            config["runtime_description"],
            f"Runtime {runtime_id}",
        )
        control.delete_agent_runtime(agentRuntimeId=runtime_id)
        wait_runtime_deleted(control, runtime_id)
    except ClientError as error:
        if error.response["Error"]["Code"] != "ResourceNotFoundException":
            raise

    iam = session.client("iam")
    role_name = config["role_name"]
    try:
        require_role_owner(iam, role_name, config["owner"])
    except ClientError as error:
        if error.response["Error"]["Code"] != "NoSuchEntity":
            raise
    try:
        iam.delete_role_policy(
            RoleName=role_name,
            PolicyName="stash-strands-runtime",
        )
    except ClientError as error:
        if error.response["Error"]["Code"] != "NoSuchEntity":
            raise
    try:
        iam.delete_role(RoleName=role_name)
    except ClientError as error:
        if error.response["Error"]["Code"] != "NoSuchEntity":
            raise

    (HERE / "runtime_config.json").unlink(missing_ok=True)
    print("Deleted the Runtime and its execution role.")
    print("The ECR repository, S3 Files, Memory, Gateway, and VPC remain.")


if __name__ == "__main__":
    main()
