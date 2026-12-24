"""Codex alias, effort and fast ids rewritten into what stock CLIProxyAPI reads."""

import runpy
from pathlib import Path

import pytest

m = runpy.run_path(str(Path(__file__).parents[1] / "scripts/account_cpa_models.py"), run_name="account_cpa_models")
normalize, picker = m["normalize"], m["picker"]
MODELS = ("gpt-5.6-sol", "gpt-6-sol", "gpt-6.1-sol", "gpt-6-luna", "gpt-5.6-luna", "gpt-6-astra", "gpt-5.4",
          "claude-sonnet-5-5", "openrouter/qwen/qwen4-max")


def body(model, **extra):
    return {"model": model, "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}], **extra}


@pytest.mark.parametrize("requested, model, tier", [
    ("sol", "gpt-6.1-sol", None),
    ("luna", "gpt-6-luna", None),
    ("sol[1m]", "gpt-6.1-sol", None),
    ("sol-fast", "gpt-6.1-sol", "priority"),
    ("gpt-5.6-sol-fast", "gpt-5.6-sol", "priority"),
    ("gpt-6-sol", "gpt-6-sol", None),
    ("sol-xhigh", "gpt-6.1-sol(xhigh)", None),
    ("gpt-6-sol-medium-fast", "gpt-6-sol(medium)", "priority"),
    ("gpt-6.1-sol-high-ultrafast", "gpt-6.1-sol(high)", "ultrafast"),
    ("gpt-6-astra-ultrafast", "gpt-6-astra", "ultrafast"),
])
def test_normalize_rewrites_codex_ids(requested, model, tier):
    original = body(requested)
    out = normalize(original, MODELS)
    assert out["model"] == model
    assert out.get("service_tier") == tier
    assert original["model"] == requested


@pytest.mark.parametrize("requested", ["gpt-6-sol", "gpt-5.4", "claude-sonnet-5-5", "opus", "openrouter/qwen/qwen4-max",
                                       "grok-composer-2.5-fast", "gpt-9-sol-fast", "terra", "gpt-6.1-sol(high)"])
def test_normalize_leaves_other_ids_untouched(requested):
    original = body(requested, speed="fast", output_config={"effort": "max"})
    assert normalize(original, MODELS) is original


def test_native_fast_flag_and_effort_pass_through():
    original = body("gpt-6.1-sol", speed="fast", output_config={"effort": "xhigh"})
    assert normalize(original, MODELS) is original
    assert normalize(body("gpt-6.1-sol-xhigh", output_config={"effort": "low"}), MODELS)["model"] == "gpt-6.1-sol(xhigh)"
    assert normalize(body("gpt-6.1-sol-high", output_config={"effort": "high"}), MODELS)["model"] == "gpt-6.1-sol(high)"


def test_ultrafast_drops_the_speed_flag_stock_would_lower_it_with():
    out = normalize(body("gpt-6.1-sol", service_tier="ultrafast", speed="fast"), MODELS)
    assert out["service_tier"] == "ultrafast" and "speed" not in out
    assert normalize(body("gpt-6.1-sol-ultrafast", speed="fast"), MODELS)["service_tier"] == "ultrafast"


@pytest.mark.parametrize("requested, extra", [
    ("gpt-6-sol-ultrafast", {}),
    ("gpt-6-sol", {"service_tier": "ultrafast"}),
    ("sol-fast", {"service_tier": "ultrafast"}),
])
def test_normalize_refuses_to_lower_silently(requested, extra):
    with pytest.raises(ValueError):
        normalize(body(requested, **extra), MODELS)


def test_explicit_medium_beats_client_default_high():
    assert normalize(body("sol-medium-fast", output_config={"effort": "high"}), MODELS)["model"] == "gpt-6.1-sol(medium)"


def test_picker_lists_aliases_and_fast_forms():
    ids = picker(MODELS)
    assert set(MODELS) <= set(ids)
    for added in ("sol", "luna", "astra", "sol-fast", "sol-xhigh-fast", "sol-high-ultrafast", "gpt-6.1-sol-fast", "gpt-6.1-sol-ultrafast", "gpt-6-astra-ultrafast"):
        assert added in ids
    for absent in ("terra", "gpt-6-sol-ultrafast", "claude-sonnet-5-5-fast", "openrouter/qwen/qwen4-max-fast"):
        assert absent not in ids
    for picked in ids:
        normalize(body(picked), MODELS)
