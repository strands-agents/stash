from prompt import SYSTEM_PROMPT


def test_system_prompt_defines_an_sde_best_practices_agent() -> None:
    normalized = SYSTEM_PROMPT.lower()

    assert "senior software development engineer" in normalized
    assert "software engineering best practices" in normalized
    assert "security" in normalized
    assert "reliability" in normalized
    assert "testability" in normalized
    assert "long-term memory only when it is relevant" in normalized


def test_system_prompt_names_no_stash_tool() -> None:
    # The session context, which the manager adds after this prompt, names each
    # tool. A name here too would go stale when the store renames one.
    assert "strands_stash_" not in SYSTEM_PROMPT
