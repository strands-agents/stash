from __future__ import annotations

import importlib.util
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from botocore.exceptions import ClientError

SAMPLE = Path(__file__).parents[1]
DEPLOY_PATH = SAMPLE / "deploy.py"
SPEC = importlib.util.spec_from_file_location("sample_deploy", DEPLOY_PATH)
assert SPEC and SPEC.loader
deploy = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(deploy)
CLEANUP_PATH = SAMPLE / "cleanup.py"
CLEANUP_SPEC = importlib.util.spec_from_file_location("sample_cleanup", CLEANUP_PATH)
assert CLEANUP_SPEC and CLEANUP_SPEC.loader
cleanup = importlib.util.module_from_spec(CLEANUP_SPEC)
CLEANUP_SPEC.loader.exec_module(cleanup)


class StandaloneSampleTests(unittest.TestCase):
    def test_the_image_builds_claude_and_stash_without_an_upstream_image(self):
        dockerfile = (SAMPLE / "Dockerfile").read_text(encoding="utf-8")

        self.assertIn("@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}", dockerfile)
        self.assertIn("@strands-agents/stash@${STASH_VERSION}", dockerfile)
        self.assertNotIn("CLAUDE_RUNTIME_IMAGE", dockerfile)

    def test_the_image_installs_the_package_that_provides_useradd(self):
        dockerfile = (SAMPLE / "Dockerfile").read_text(encoding="utf-8")

        install = dockerfile.index("dnf install")
        useradd = dockerfile.index("RUN useradd")
        self.assertIn("shadow-utils", dockerfile[install:useradd])

    def test_new_role_waits_after_its_permissions_are_attached(self):
        events = []

        class Iam:
            def get_role(self, **_kwargs):
                raise ClientError(
                    {"Error": {"Code": "NoSuchEntity", "Message": "missing"}},
                    "GetRole",
                )

            def create_role(self, **_kwargs):
                events.append("create")
                return {"Role": {"Arn": "arn:aws:iam::123456789012:role/sample"}}

            def update_assume_role_policy(self, **_kwargs):
                events.append("trust")

            def put_role_policy(self, **_kwargs):
                events.append("permissions")

        with patch.object(deploy.time, "sleep", side_effect=lambda _: events.append("wait")):
            deploy.ensure_role(
                Iam(),
                role_name="sample",
                region="us-west-2",
                account="123456789012",
                owner="owner",
                policy={"Version": "2012-10-17", "Statement": []},
            )

        self.assertEqual(events, ["create", "trust", "permissions", "wait"])

    def test_existing_role_update_does_not_wait_for_creation_propagation(self):
        events = []

        class Iam:
            def get_role(self, **_kwargs):
                return {"Role": {"Arn": "arn:aws:iam::123456789012:role/sample"}}

            def list_role_tags(self, **_kwargs):
                return {"Tags": [{"Key": deploy.OWNER_TAG_KEY, "Value": "owner"}]}

            def update_assume_role_policy(self, **_kwargs):
                events.append("trust")

            def put_role_policy(self, **_kwargs):
                events.append("permissions")

        with patch.object(deploy.time, "sleep", side_effect=lambda _: events.append("wait")):
            deploy.ensure_role(
                Iam(),
                role_name="sample",
                region="us-west-2",
                account="123456789012",
                owner="owner",
                policy={"Version": "2012-10-17", "Statement": []},
            )

        self.assertEqual(events, ["trust", "permissions"])

    def test_the_image_build_keeps_ecr_credentials_out_of_the_user_config(self):
        script = (SAMPLE / "build-and-push.sh").read_text(encoding="utf-8")

        self.assertIn('docker_config="$(mktemp -d)"', script)
        self.assertIn('docker --config "$docker_config" login', script)
        self.assertIn('docker --config "$docker_config" buildx build', script)
        self.assertIn('rm -rf "$docker_config"', script)

    def test_optional_bucket_explicitly_blocks_public_access(self):
        script = (SAMPLE / "infra/deploy.sh").read_text(encoding="utf-8")

        self.assertIn("put-public-access-block", script)
        self.assertIn("RestrictPublicBuckets=true", script)

    def test_the_connector_imports_no_upstream_sample_module(self):
        connector = (SAMPLE / "connect.py").read_text(encoding="utf-8")

        self.assertIn("AgentCoreRuntimeClient", connector)
        self.assertIn("type=session_id", connector)
        self.assertNotIn("runtime_connect", connector)

    def test_runtime_fields_include_storage_and_stash_configuration(self):
        environment = {
            "AWS_REGION": "us-west-2",
            "CLAUDE_MODEL_ID": "model",
            "MEMORY_ARN": "arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/m",
            "STASH_ACTOR_ID": "actor",
            "GATEWAY_URL": "https://gateway.example/mcp",
            "GATEWAY_TARGET": "web-search",
        }
        with patch.dict(os.environ, environment, clear=True):
            fields = deploy.runtime_fields(
                image_uri="123456789012.dkr.ecr.us-west-2.amazonaws.com/sample:latest",
                role_arn="arn:aws:iam::123456789012:role/runtime",
                subnets=["subnet-a", "subnet-b"],
                security_groups=["sg-a"],
                access_point_arn=(
                    "arn:aws:s3files:us-west-2:123456789012:"
                    "file-system/fs/access-point/ap"
                ),
                description="owned runtime",
            )

        self.assertEqual(fields["environmentVariables"]["STASH_ACTOR_ID"], "actor")
        self.assertEqual(
            fields["filesystemConfigurations"][0]["s3FilesAccessPoint"]["mountPath"],
            "/mnt/s3files",
        )
        self.assertEqual(
            fields["networkConfiguration"]["networkModeConfig"]["subnets"],
            ["subnet-a", "subnet-b"],
        )
        self.assertEqual(fields["description"], "owned runtime")

    def test_env_loading_does_not_replace_an_explicit_shell_value(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / ".env"
            path.write_text("AWS_REGION=us-east-1\n", encoding="utf-8")
            with patch.dict(os.environ, {"AWS_REGION": "us-west-2"}, clear=True):
                deploy.load_env(path)
                self.assertEqual(os.environ["AWS_REGION"], "us-west-2")

    def test_runtime_role_is_assumable_only_by_agentcore(self):
        policy = deploy.trust_policy("us-west-2", "123456789012")

        self.assertEqual(len(policy["Statement"]), 1)
        self.assertEqual(
            policy["Statement"][0]["Principal"]["Service"],
            "bedrock-agentcore.amazonaws.com",
        )

    def test_access_point_arn_must_include_its_file_system(self):
        with self.assertRaisesRegex(SystemExit, "file-system"):
            deploy.file_system_arn(
                "arn:aws:s3files:us-west-2:123456789012:access-point/ap"
            )
        self.assertEqual(
            deploy.file_system_arn(
                "arn:aws:s3files:us-west-2:123456789012:"
                "file-system/fs-123/access-point/fsap-456"
            ),
            "arn:aws:s3files:us-west-2:123456789012:file-system/fs-123",
        )

    def test_cleanup_stops_waiting_for_a_stuck_runtime(self):
        class Control:
            def get_agent_runtime(self, **_kwargs):
                return {"status": "DELETING"}

        with (
            patch.object(cleanup.time, "monotonic", side_effect=[0, 0, 601]),
            patch.object(cleanup.time, "sleep"),
            self.assertRaisesRegex(TimeoutError, "was not deleted"),
        ):
            cleanup.wait_runtime_deleted(Control(), "runtime")

    def test_deployment_scope_is_checked_before_resources_are_mutated(self):
        with self.assertRaisesRegex(SystemExit, "active credentials"):
            deploy.validate_deployment_scope(
                caller_account="123456789012",
                region="us-west-2",
                image_uri=(
                    "123456789012.dkr.ecr.us-west-2.amazonaws.com/sample:latest"
                ),
                memory_arn=(
                    "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/m"
                ),
                gateway_arn=(
                    "arn:aws:bedrock-agentcore:us-west-2:"
                    "123456789012:gateway/g"
                ),
                access_point_arn=(
                    "arn:aws:s3files:us-west-2:123456789012:"
                    "file-system/fs-1/access-point/fsap-1"
                ),
            )

    def test_cleanup_rejects_a_runtime_owned_by_another_checkout(self):
        with self.assertRaisesRegex(SystemExit, "not owned"):
            cleanup.require_description(
                {"description": "another sample"},
                "this sample",
                "Runtime runtime",
            )


if __name__ == "__main__":
    unittest.main()
