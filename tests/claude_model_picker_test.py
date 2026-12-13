"""Run with uv run --no-project --with pytest pytest tests/claude_model_picker_test.py."""

import json
import runpy
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).parents[1] / "scripts/claude-model-picker"
SERVED = [
    "claude-mythos-5-2 (anthropic)",
    "glm-5.4 (zai)",
    "kimi-k3 (kimi)",
    "agy:gemini-4-high (agy)",
    "composer-2.5 (cursor)",
    "cursor-cli:grok-high (cursor-cli)",
    "nvidia/z-ai/glm-5.3-flash (nvidia)",
]


@pytest.fixture
def run(tmp_path, monkeypatch):
    picker = runpy.run_path(str(SCRIPT))
    asked = []

    def served_models(proxy, ca):
        asked.append((proxy, ca))
        return list(served)

    served = list(SERVED)
    monkeypatch.setitem(picker["router"], "served_models", served_models)
    accounts = tmp_path / "accounts.json"
    accounts.write_text(json.dumps({"via": ["http://127.0.0.1:18790"], "via_ca": str(tmp_path / "ca.pem")}))

    def go(settings, *flags, models=None):
        if models is not None:
            served[:] = models
        monkeypatch.setattr(sys, "argv", ["claude-model-picker", "--accounts-file", str(accounts),
                                          "--settings-file", str(settings), *flags])
        picker["main"]()
        return asked

    return go


def settings_file(tmp_path, content):
    real = tmp_path / "home/settings.json"
    real.parent.mkdir()
    real.write_text(json.dumps(content))
    link = tmp_path / "profile-settings.json"
    link.symlink_to(real)
    return link, real


def models(path):
    return [row["model"] for row in json.loads(path.read_text())["modelPicker"]["options"]]


def frontmatter(path):
    header = path.read_text().split("---")[1]
    return {
        key: json.loads(value)
        for key, value in (line.split(": ", 1) for line in header.splitlines() if line)
    }


def agent_files(real):
    return real.parent / "agents"


def test_writes_every_non_claude_model_through_the_symlink_keeping_other_settings(tmp_path, run):
    link, real = settings_file(tmp_path, {"theme": "dark", "modelPicker": {"replaceBuiltInOptions": False, "options": [
        {"model": "mine", "label": "Mine"},
        {"model": "glm-5.4", "label": "hand-added"},
        {"model": "gone-model", "label": "old", "description": "zai via cc-proxy"},
    ]}})
    asked = run(link)
    assert asked == [("http://127.0.0.1:18790", str(tmp_path / "ca.pem"))]
    assert link.is_symlink()
    saved = json.loads(real.read_text())
    assert saved["theme"] == "dark" and saved["modelPicker"]["replaceBuiltInOptions"] is False
    assert models(real) == [
        "mine", "glm-5.4", "kimi-k3", "agy:gemini-4-high", "composer-2.5", "cursor-cli:grok-high",
        "nvidia/z-ai/glm-5.3-flash"]
    assert saved["modelPicker"]["options"][1] == {
        "model": "glm-5.4", "label": "glm-5.4 (zai)", "description": "zai via cc-proxy"}
    assert len(list(real.parent.glob("settings.json.bak-model-picker-*"))) == 1


def test_generates_exact_model_agents_only_for_handback_capable_backends(tmp_path, run):
    link, real = settings_file(tmp_path, {})
    run(link)

    expected = {
        "claude-mythos-5-2": "claude-mythos-5-2",
        "glm-5-4": "glm-5.4",
        "kimi-k3": "kimi-k3",
        "nvidia-z-ai-glm-5-3-flash": "nvidia/z-ai/glm-5.3-flash",
    }
    assert {path.stem for path in agent_files(real).glob("*.md")} == set(expected)
    for name, model in expected.items():
        path = agent_files(real) / f"{name}.md"
        assert frontmatter(path) == {
            "name": name,
            "description": f"General-purpose subagent using {model} via cc-proxy",
            "model": model,
        }
        assert "Complete the assigned task independently" in path.read_text()


def test_second_run_changes_nothing_and_makes_no_backup(tmp_path, run):
    link, real = settings_file(tmp_path, {})
    run(link)
    written = real.read_text()
    agents = {path: (path.read_bytes(), path.stat().st_mtime_ns) for path in agent_files(real).iterdir()}
    run(link)
    assert real.read_text() == written
    assert {path: (path.read_bytes(), path.stat().st_mtime_ns) for path in agent_files(real).iterdir()} == agents
    assert len(list(real.parent.glob("settings.json.bak-model-picker-*"))) == 1


def test_a_removed_backend_disappears_on_the_next_run(tmp_path, run):
    link, real = settings_file(tmp_path, {})
    run(link)
    run(link, models=["glm-5.4 (zai)"])
    assert models(real) == ["glm-5.4"]
    assert {path.name for path in agent_files(real).iterdir()} == {"glm-5-4.md"}


def test_cursor_cutover_lists_every_catalog_variant_and_drops_cursor_cli_rows(tmp_path, run):
    link, real = settings_file(tmp_path, {})
    run(link)
    variants = ["cursor:gpt-5.5-low", "cursor:gpt-5.5-high", "cursor:gpt-5.5-high-fast",
                "cursor:claude-opus-5-5-high", "cursor:claude-opus-5-5-max"]
    run(link, models=[f"{model} (cursor)" for model in variants])
    assert models(real) == variants
    assert not list(agent_files(real).glob("cursor*.md"))


def test_hidden_ids_are_never_listed_and_a_previous_row_is_removed(tmp_path, run):
    old = {"model": "cursor:composer-2.5", "label": "x", "description": "cursor via cc-proxy"}
    link, real = settings_file(tmp_path, {"modelPicker": {"options": [old]}})
    run(link, models=["cursor:composer-2.5 (cursor)", "cursor:gpt-5.5-high (cursor)"])
    assert models(real) == ["cursor:gpt-5.5-high"]


def test_cursor_discovery_never_enables_handback_and_prunes_only_generated_agents(tmp_path, run):
    picker = runpy.run_path(str(SCRIPT))
    link, real = settings_file(tmp_path, {})
    directory = agent_files(real)
    directory.mkdir()
    for name, model in [("cursor-gpt-5-5", "cursor:gpt-5.5"),
                        ("cursor-cli-gpt-5-5", "cursor-cli:gpt-5.5"),
                        ("agy-gemini-4-high", "agy:gemini-4-high")]:
        (directory / f"{name}.md").write_text(picker["agent_text"](name, model))
    manual = directory / "cursor-reviewer.md"
    manual.write_text("---\nname: cursor-reviewer\nmodel: cursor:gpt-5.5\n---\nHand-written agent.\n")
    before = manual.read_bytes()
    served = ["cursor:gpt-5.5 (cursor)", "cursor:gpt-5.5-high (cursor)",
              "cursor-cli:gpt-5.5 (cursor-cli)", "agy:gemini-4-high (agy)", "kimi-k3 (kimi)"]
    run(link, "--dry-run", models=served)
    assert len(list(directory.glob("*.md"))) == 4
    assert json.loads(real.read_text()) == {}
    run(link, models=served)
    assert {path.name for path in directory.glob("*.md")} == {"cursor-reviewer.md", "kimi-k3.md"}
    assert manual.read_bytes() == before
    assert "cursor:gpt-5.5" in models(real)
    assert frontmatter(directory / "kimi-k3.md")["model"] == "kimi-k3"


def test_hand_written_agents_are_preserved_and_reported(tmp_path, run, capsys):
    link, real = settings_file(tmp_path, {})
    agent_files(real).mkdir()
    same_name = agent_files(real) / "kimi-k3.md"
    unrelated = agent_files(real) / "my-reviewer.md"
    same_name.write_text("my same-name agent\n")
    unrelated.write_text("my unrelated agent\n")

    run(link)

    assert same_name.read_text() == "my same-name agent\n"
    assert unrelated.read_text() == "my unrelated agent\n"
    output = capsys.readouterr().out
    assert f"{same_name}: skipped (hand-written)" in output
    assert (agent_files(real) / "glm-5-4.md").exists()


def test_sanitized_name_collision_refuses_all_writes(tmp_path, run):
    link, real = settings_file(tmp_path, {"theme": "dark"})
    before = real.read_text()
    with pytest.raises(ValueError, match="collision.*foo-bar"):
        run(link, models=["foo.bar (kimi)", "foo-bar (gemini)"])
    assert real.read_text() == before
    assert not agent_files(real).exists()
    assert not list(real.parent.glob("settings.json.bak-*"))


def test_dry_run_writes_nothing(tmp_path, run, capsys):
    link, real = settings_file(tmp_path, {"theme": "dark"})
    run(link, "--dry-run")
    assert json.loads(real.read_text()) == {"theme": "dark"}
    assert "+ glm-5.4" in capsys.readouterr().out
    assert not list(real.parent.glob("settings.json.bak-*"))
    assert not agent_files(real).exists()


def test_an_unreachable_proxy_leaves_settings_and_agents_untouched(tmp_path, run):
    link, real = settings_file(tmp_path, {"modelPicker": {"options": [{"model": "glm-5.4"}]}})
    run(link)
    before = real.read_text()
    agents_before = {path: path.read_bytes() for path in agent_files(real).iterdir()}
    with pytest.raises(RuntimeError, match="left unchanged"):
        run(link, models=[])
    assert real.read_text() == before
    assert {path: path.read_bytes() for path in agent_files(real).iterdir()} == agents_before


def test_the_command_exits_non_zero_when_the_proxy_cannot_be_asked(tmp_path):
    settings = tmp_path / "settings.json"
    settings.write_text("{}")
    result = subprocess.run(
        [sys.executable, str(SCRIPT), "--via", "http://127.0.0.1:9", "--via-ca", str(tmp_path / "none.pem"),
         "--settings-file", str(settings)], check=False, capture_output=True, text=True)
    assert result.returncode == 1
    assert "left unchanged" in result.stderr
    assert settings.read_text() == "{}"
    assert not (tmp_path / "agents").exists()
