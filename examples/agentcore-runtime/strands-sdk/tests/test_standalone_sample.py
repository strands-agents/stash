from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path
from unittest.mock import patch

from botocore.exceptions import ClientError

SAMPLE = Path(__file__).parents[1]


def load(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, SAMPLE / filename)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


deploy = load("strands_sample_deploy", "deploy.py")
invoke = load("strands_sample_invoke", "invoke.py")
cleanup = load("strands_sample_cleanup", "cleanup.py")


class StandaloneSampleTests(unittest.TestCase):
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

    def test_explicit_session_id_matches_runtime_and_manager_limits(self):
        value = "00000000-0000-4000-8000-000000000123"

        self.assertEqual(invoke.session_id(value), value)
        with self.assertRaisesRegex(Exception, "33-100"):
            invoke.session_id("research-session-1")

    def test_invoke_retries_a_session_transition_conflict(self):
        class Client:
            calls = 0

            def invoke_agent_runtime(self, **_kwargs):
                self.calls += 1
                if self.calls == 1:
                    raise ClientError(
                        {
                            "Error": {
                                "Code": "ConflictException",
                                "Message": "stopping",
                            }
                        },
                        "InvokeAgentRuntime",
                    )
                return {"response": object()}

        client = Client()
        with patch.object(invoke.time, "sleep"):
            response = invoke.invoke_with_retry(
                client,
                config={"runtime_arn": "arn", "endpoint_name": "live"},
                session="00000000-0000-4000-8000-000000000123",
                prompt="hello",
            )

        self.assertIn("response", response)
        self.assertEqual(client.calls, 2)

    def test_strands_infrastructure_names_do_not_collide_with_claude(self):
        template = (SAMPLE / "infra/template.yaml").read_text(encoding="utf-8")
        script = (SAMPLE / "infra/deploy.sh").read_text(encoding="utf-8")

        self.assertNotIn("stash-claude", template)
        self.assertNotIn("stash-claude", script)
        self.assertIn("stash-strands-runtime-infra", script)
        self.assertIn("put-public-access-block", script)
        self.assertIn("RestrictPublicBuckets=true", script)

    def test_the_image_build_keeps_ecr_credentials_out_of_the_user_config(self):
        script = (SAMPLE / "build-and-push.sh").read_text(encoding="utf-8")

        self.assertIn('docker_config="$(mktemp -d)"', script)
        self.assertIn('docker --config "$docker_config" login', script)
        self.assertIn('docker --config "$docker_config" buildx build', script)
        self.assertIn('rm -rf "$docker_config"', script)

    def test_cleanup_waits_until_the_endpoint_is_absent(self):
        class Control:
            def get_agent_runtime_endpoint(self, **_kwargs):
                from botocore.exceptions import ClientError

                raise ClientError(
                    {
                        "Error": {
                            "Code": "ResourceNotFoundException",
                            "Message": "gone",
                        }
                    },
                    "GetAgentRuntimeEndpoint",
                )

        cleanup.wait_endpoint_deleted(Control(), "runtime", "live")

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
                    "arn:aws:bedrock-agentcore:us-west-2:999999999999:memory/m"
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

    def test_cleanup_rejects_an_endpoint_owned_by_another_checkout(self):
        with self.assertRaisesRegex(SystemExit, "not owned"):
            cleanup.require_description(
                {"description": "another sample"},
                "this sample",
                "Runtime endpoint live",
            )


if __name__ == "__main__":
    unittest.main()
