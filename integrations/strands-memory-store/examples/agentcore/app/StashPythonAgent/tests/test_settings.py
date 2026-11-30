from pathlib import Path
from uuid import UUID

import pytest

from settings import DEFAULT_MODEL_ID, create_run_session_id, extract_prompt, load_settings


def test_create_run_session_id_contains_a_unique_uuid_v4() -> None:
    first = create_run_session_id()
    second = create_run_session_id()

    assert first.startswith("stash-run-")
    assert UUID(first.removeprefix("stash-run-")).version == 4
    assert first != second


def test_load_settings_uses_optional_defaults(tmp_path: Path) -> None:
    config_path = tmp_path / "stash.toml"

    settings = load_settings({"STASH_CONFIG": str(config_path)})

    assert settings.config_path == str(config_path)
    assert settings.mount_name == "agentcore-example"
    assert settings.command == "stash"
    assert settings.model_id == DEFAULT_MODEL_ID


def test_load_settings_rejects_a_missing_or_relative_config_path() -> None:
    with pytest.raises(RuntimeError, match="STASH_CONFIG"):
        load_settings({})
    with pytest.raises(RuntimeError, match="absolute path"):
        load_settings({"STASH_CONFIG": "stash.toml"})


def test_load_settings_accepts_overrides(tmp_path: Path) -> None:
    settings = load_settings(
        {
            "STASH_CONFIG": str(tmp_path / "stash.toml"),
            "STASH_MOUNT_NAME": "team-memory",
            "STASH_COMMAND": "/opt/stash/bin/stash",
            "BEDROCK_MODEL_ID": "example.model-v1",
        }
    )

    assert settings.mount_name == "team-memory"
    assert settings.command == "/opt/stash/bin/stash"
    assert settings.model_id == "example.model-v1"


def test_extract_prompt_returns_string() -> None:
    assert extract_prompt({"prompt": "remember this"}) == "remember this"


@pytest.mark.parametrize("payload", [None, {}, {"prompt": 42}, {"prompt": "  "}])
def test_extract_prompt_rejects_invalid_payload(payload: object) -> None:
    with pytest.raises(ValueError):
        extract_prompt(payload)
