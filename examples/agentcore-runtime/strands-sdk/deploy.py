#!/usr/bin/env python3
"""Create or update the standalone Strands and Stash AgentCore Runtime."""

from __future__ import annotations

import json
import os
import time
import uuid
from pathlib import Path

import boto3
from botocore.exceptions import ClientError

HERE = Path(__file__).resolve().parent
READY_TIMEOUT_SECONDS = 900
OWNER_TAG_KEY = "StashSampleOwner"


def load_env(path: Path = HERE / ".env") -> None:
    if not path.exists():
        raise SystemExit("Copy sample.env to .env and fill in its values first.")
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        key, separator, value = line.partition("=")
        if not separator or not key:
            raise SystemExit(f"Invalid .env line: {raw}")
        os.environ.setdefault(key, value)


def required(name: str) -> str:
    value = os.environ.get(name, "").strip()
    if not value or "REPLACE_ME" in value:
        raise SystemExit(f"Set {name} in .env.")
    return value


def values(name: str) -> list[str]:
    result = [value.strip() for value in required(name).split(",") if value.strip()]
    if not result:
        raise SystemExit(f"Set at least one value for {name} in .env.")
    return result


def arn_scope(arn: str) -> tuple[str, str]:
    parts = arn.split(":")
    if len(parts) < 6 or not parts[3] or not parts[4]:
        raise SystemExit(f"Invalid regional ARN: {arn}")
    return parts[3], parts[4]


def sample_owner() -> str:
    path = HERE / ".sample-owner"
    try:
        owner = path.read_text(encoding="utf-8").strip()
        uuid.UUID(owner)
        return owner
    except FileNotFoundError:
        owner = str(uuid.uuid4())
        path.write_text(owner + "\n", encoding="utf-8")
        path.chmod(0o600)
        return owner
    except ValueError as error:
        raise SystemExit(".sample-owner is not a valid UUID") from error


def owned_description(label: str, owner: str) -> str:
    return f"{label} [stash-sample-owner:{owner}]"


def validate_deployment_scope(
    *,
    caller_account: str,
    region: str,
    image_uri: str,
    memory_arn: str,
    gateway_arn: str,
    access_point_arn: str,
) -> None:
    resources = {
        "MEMORY_ARN": arn_scope(memory_arn),
        "GATEWAY_ARN": arn_scope(gateway_arn),
        "S3_FILES_ACCESS_POINT_ARN": arn_scope(access_point_arn),
    }
    image_account, image_region, _ = repository_from_image(image_uri)
    resources["image URI"] = (image_region, image_account)
    for label, (resource_region, resource_account) in resources.items():
        if resource_region != region or resource_account != caller_account:
            raise SystemExit(
                f"{label} targets {resource_account}/{resource_region}, "
                f"but the active credentials target {caller_account}/{region}"
            )


def repository_from_image(image_uri: str) -> tuple[str, str, str]:
    try:
        registry, repository_tag = image_uri.split("/", 1)
        account, suffix = registry.split(".dkr.ecr.", 1)
        region = suffix.split(".", 1)[0]
        repository = repository_tag.split("@", 1)[0].split(":", 1)[0]
    except ValueError as error:
        raise SystemExit(f"Invalid ECR image URI: {image_uri}") from error
    return account, region, repository


def trust_policy(region: str, account: str) -> dict:
    return {
        "Version": "2012-10-17",
        "Statement": [
            {
                "Effect": "Allow",
                "Principal": {"Service": "bedrock-agentcore.amazonaws.com"},
                "Action": "sts:AssumeRole",
                "Condition": {
                    "StringEquals": {"aws:SourceAccount": account},
                    "ArnLike": {
                        "aws:SourceArn": (
                            f"arn:aws:bedrock-agentcore:{region}:{account}:runtime/*"
                        )
                    },
                },
            },
        ],
    }


def file_system_arn(access_point_arn: str) -> str:
    marker = "/access-point/"
    resource = access_point_arn.split(":", 5)[-1]
    fields = resource.split("/")
    if (
        len(fields) != 4
        or fields[0] != "file-system"
        or not fields[1].startswith("fs-")
        or fields[2] != "access-point"
        or not fields[3].startswith("fsap-")
    ):
        raise SystemExit(
            "S3_FILES_ACCESS_POINT_ARN must include "
            "file-system/fs-<id>/access-point/fsap-<id>"
        )
    return access_point_arn.rsplit(marker, 1)[0]


def role_policy(
    *,
    region: str,
    account: str,
    image_uri: str,
    memory_arn: str,
    gateway_arn: str,
    access_point_arn: str,
) -> dict:
    image_account, image_region, repository = repository_from_image(image_uri)
    file_system = file_system_arn(access_point_arn)
    return {
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "EcrAuthorization",
                "Effect": "Allow",
                "Action": "ecr:GetAuthorizationToken",
                "Resource": "*",
            },
            {
                "Sid": "PullRuntimeImage",
                "Effect": "Allow",
                "Action": [
                    "ecr:BatchCheckLayerAvailability",
                    "ecr:BatchGetImage",
                    "ecr:GetDownloadUrlForLayer",
                ],
                "Resource": (
                    f"arn:aws:ecr:{image_region}:{image_account}:repository/{repository}"
                ),
            },
            {
                "Sid": "RuntimeLogs",
                "Effect": "Allow",
                "Action": [
                    "logs:CreateLogGroup",
                    "logs:CreateLogStream",
                    "logs:DescribeLogStreams",
                    "logs:PutLogEvents",
                ],
                "Resource": f"arn:aws:logs:{region}:{account}:log-group:/aws/bedrock-agentcore/*",
            },
            {
                "Sid": "InvokeModel",
                "Effect": "Allow",
                "Action": [
                    "bedrock:InvokeModel",
                    "bedrock:InvokeModelWithResponseStream",
                ],
                "Resource": [
                    "arn:aws:bedrock:*::foundation-model/*",
                    f"arn:aws:bedrock:{region}:{account}:*",
                ],
            },
            {
                "Sid": "UseMemory",
                "Effect": "Allow",
                "Action": [
                    "bedrock-agentcore:CreateEvent",
                    "bedrock-agentcore:GetMemoryRecord",
                    "bedrock-agentcore:ListMemoryRecords",
                    "bedrock-agentcore:RetrieveMemoryRecords",
                ],
                "Resource": memory_arn,
            },
            {
                "Sid": "InvokeGateway",
                "Effect": "Allow",
                "Action": "bedrock-agentcore:InvokeGateway",
                "Resource": gateway_arn,
            },
            {
                "Sid": "MountS3Files",
                "Effect": "Allow",
                "Action": [
                    "s3files:ClientMount",
                    "s3files:ClientRootAccess",
                    "s3files:ClientWrite",
                    "s3files:DescribeMountTargets",
                    "s3files:GetAccessPoint",
                    "s3files:GetFileSystem",
                    "s3files:GetMountTarget",
                    "s3files:ListMountTargets",
                ],
                "Resource": [file_system, access_point_arn],
            },
        ],
    }


def runtime_fields(
    *,
    image_uri: str,
    role_arn: str,
    subnets: list[str],
    security_groups: list[str],
    access_point_arn: str,
    description: str,
) -> dict:
    return {
        "agentRuntimeArtifact": {
            "containerConfiguration": {"containerUri": image_uri}
        },
        "roleArn": role_arn,
        "networkConfiguration": {
            "networkMode": "VPC",
            "networkModeConfig": {
                "subnets": subnets,
                "securityGroups": security_groups,
            },
        },
        "protocolConfiguration": {"serverProtocol": "HTTP"},
        "environmentVariables": {
            "AWS_REGION": required("AWS_REGION"),
            "BEDROCK_MODEL_ID": required("BEDROCK_MODEL_ID"),
            "STASH_MEMORY_ARN": required("MEMORY_ARN"),
            "STASH_ACTOR_ID": required("STASH_ACTOR_ID"),
            "STASH_GATEWAY_URL": required("GATEWAY_URL"),
            "STASH_GATEWAY_TARGET": required("GATEWAY_TARGET"),
            "STASH_S3FILES_ROOT": "/mnt/s3files",
        },
        "filesystemConfigurations": [
            {
                "s3FilesAccessPoint": {
                    "accessPointArn": access_point_arn,
                    "mountPath": "/mnt/s3files",
                }
            }
        ],
        "description": description,
    }


def ensure_role(
    iam,
    *,
    role_name: str,
    region: str,
    account: str,
    owner: str,
    policy: dict,
) -> str:
    created = False
    try:
        role = iam.get_role(RoleName=role_name)["Role"]
    except ClientError as error:
        if error.response["Error"]["Code"] != "NoSuchEntity":
            raise
        role = iam.create_role(
            RoleName=role_name,
            AssumeRolePolicyDocument=json.dumps(trust_policy(region, account)),
            Description="AgentCore Runtime role for the Stash Strands sample",
            Tags=[{"Key": OWNER_TAG_KEY, "Value": owner}],
        )["Role"]
        created = True
    else:
        tags = {
            tag["Key"]: tag["Value"]
            for tag in iam.list_role_tags(RoleName=role_name).get("Tags", [])
        }
        if tags.get(OWNER_TAG_KEY) != owner:
            raise SystemExit(
                f"IAM role {role_name} is not owned by this sample checkout"
            )
    iam.update_assume_role_policy(
        RoleName=role_name,
        PolicyDocument=json.dumps(trust_policy(region, account)),
    )
    iam.put_role_policy(
        RoleName=role_name,
        PolicyName="stash-strands-runtime",
        PolicyDocument=json.dumps(policy),
    )
    if created:
        time.sleep(20)
    return role["Arn"]


def find_runtime(control, name: str) -> dict | None:
    for page in control.get_paginator("list_agent_runtimes").paginate():
        for runtime in page.get("agentRuntimes", []):
            if runtime.get("agentRuntimeName") == name:
                return control.get_agent_runtime(
                    agentRuntimeId=runtime["agentRuntimeId"]
                )
    return None


def wait_ready(control, runtime_id: str, version: str) -> dict:
    deadline = time.monotonic() + READY_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        current = control.get_agent_runtime(agentRuntimeId=runtime_id)
        status = current.get("status", "UNKNOWN")
        observed = str(current.get("agentRuntimeVersion", ""))
        print(f"Runtime {runtime_id}: {status}, revision {observed}")
        if observed == str(version) and status == "READY":
            return current
        if observed == str(version) and status.endswith("FAILED"):
            raise RuntimeError(current.get("failureReason") or status)
        time.sleep(10)
    raise TimeoutError(f"Runtime {runtime_id} did not become READY")


def deploy(control, *, name: str, fields: dict, description: str) -> dict:
    current = find_runtime(control, name)
    if current is None:
        response = control.create_agent_runtime(
            agentRuntimeName=name,
            platformVersion="V2",
            clientToken=str(uuid.uuid4()),
            **fields,
        )
    else:
        if current.get("description") != description:
            raise SystemExit(
                f"Runtime {name} is not owned by this sample checkout"
            )
        response = control.update_agent_runtime(
            agentRuntimeId=current["agentRuntimeId"],
            platformVersion="V2",
            clientToken=str(uuid.uuid4()),
            **fields,
        )
    return wait_ready(
        control,
        response["agentRuntimeId"],
        str(response["agentRuntimeVersion"]),
    )


def ensure_endpoint(
    control,
    runtime_id: str,
    version: str,
    name: str,
    description: str,
) -> None:
    try:
        endpoint = control.get_agent_runtime_endpoint(
            agentRuntimeId=runtime_id,
            endpointName=name,
        )
    except ClientError as error:
        if error.response["Error"]["Code"] != "ResourceNotFoundException":
            raise
        control.create_agent_runtime_endpoint(
            agentRuntimeId=runtime_id,
            name=name,
            agentRuntimeVersion=str(version),
            clientToken=str(uuid.uuid4()),
            description=description,
        )
    else:
        if endpoint.get("description") != description:
            raise SystemExit(
                f"Runtime endpoint {name} is not owned by this sample checkout"
            )
        if str(endpoint.get("agentRuntimeVersion", "")) != str(version):
            control.update_agent_runtime_endpoint(
                agentRuntimeId=runtime_id,
                endpointName=name,
                agentRuntimeVersion=str(version),
                clientToken=str(uuid.uuid4()),
                description=description,
            )
    deadline = time.monotonic() + READY_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        endpoint = control.get_agent_runtime_endpoint(
            agentRuntimeId=runtime_id,
            endpointName=name,
        )
        if endpoint.get("status") == "READY":
            return
        if str(endpoint.get("status", "")).endswith("FAILED"):
            raise RuntimeError(endpoint.get("failureReason") or endpoint["status"])
        time.sleep(10)
    raise TimeoutError(f"Runtime endpoint {name} did not become READY")


def main() -> None:
    load_env()
    region = required("AWS_REGION")
    memory_arn = required("MEMORY_ARN")
    try:
        image_uri = (HERE / ".image-uri").read_text(encoding="utf-8").strip()
    except FileNotFoundError as error:
        raise SystemExit("Run build-and-push.sh before deploy.py.") from error
    access_point_arn = required("S3_FILES_ACCESS_POINT_ARN")
    gateway_arn = required("GATEWAY_ARN")
    role_name = f"{required('RUNTIME_NAME')}-{region}-role"
    owner = sample_owner()
    runtime_description = owned_description(
        "Standalone Strands agent with Stash", owner
    )
    endpoint_description = owned_description(
        "Strands Stash sample endpoint", owner
    )

    session = boto3.Session(region_name=region)
    caller_account = session.client("sts").get_caller_identity()["Account"]
    validate_deployment_scope(
        caller_account=caller_account,
        region=region,
        image_uri=image_uri,
        memory_arn=memory_arn,
        gateway_arn=gateway_arn,
        access_point_arn=access_point_arn,
    )
    account = caller_account
    role_arn = ensure_role(
        session.client("iam"),
        role_name=role_name,
        region=region,
        account=account,
        owner=owner,
        policy=role_policy(
            region=region,
            account=account,
            image_uri=image_uri,
            memory_arn=memory_arn,
            gateway_arn=gateway_arn,
            access_point_arn=access_point_arn,
        ),
    )
    control = session.client("bedrock-agentcore-control")
    ready = deploy(
        control,
        name=required("RUNTIME_NAME"),
        description=runtime_description,
        fields=runtime_fields(
            image_uri=image_uri,
            role_arn=role_arn,
            subnets=values("SUBNET_IDS"),
            security_groups=values("SECURITY_GROUP_IDS"),
            access_point_arn=access_point_arn,
            description=runtime_description,
        ),
    )
    endpoint_name = required("RUNTIME_ENDPOINT")
    ensure_endpoint(
        control,
        ready["agentRuntimeId"],
        str(ready["agentRuntimeVersion"]),
        endpoint_name,
        endpoint_description,
    )
    output = {
        "runtime_id": ready["agentRuntimeId"],
        "runtime_arn": ready["agentRuntimeArn"],
        "runtime_version": ready["agentRuntimeVersion"],
        "platform_version": ready["platformVersion"],
        "region": region,
        "role_name": role_name,
        "image_uri": image_uri,
        "endpoint_name": endpoint_name,
        "endpoint_description": endpoint_description,
        "owner": owner,
        "runtime_description": runtime_description,
    }
    (HERE / "runtime_config.json").write_text(
        json.dumps(output, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"Runtime READY: {output['runtime_arn']}")
    print("Invoke with: python invoke.py 'Research a current topic'")


if __name__ == "__main__":
    main()
