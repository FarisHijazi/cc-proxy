"""Codex model ids for stock CLIProxyAPI: the alias, effort and fast forms of
src/providers/codex/translate/model_allowlist.rs, turned into what stock v8.1.27 reads.

Stock already maps `speed: "fast"` and `service_tier` to the Codex service tier, and
`model(level)` to reasoning.effort (a suffix beats `output_config.effort`). This module only
rewrites the local id forms into those: `<id or family>[-medium|-high|-xhigh][-fast|-ultrafast]`.
"""

FAMILIES = ("astra", "sol", "luna", "terra")
ULTRAFAST_MODELS = ("gpt-6-astra", "gpt-6.1-sol")
ID_EFFORTS = ("medium", "high", "xhigh")
TIER_ORDER = (None, "priority", "ultrafast")


def _is_codex(model):
    return model.startswith("gpt-") and "/" not in model


def _version(model, family):
    version = model[4:].removesuffix(f"-{family}")
    parts = version.split(".")
    if model[4:] == version or not all(p.isdigit() for p in parts):
        return None
    return tuple(map(int, parts))


def _family_latest(family, models):
    found = [(v, m) for m in models if _is_codex(m) and (v := _version(m, family))]
    return max(found)[1] if found else None


def _resolve(name, models):
    if name in FAMILIES:
        return _family_latest(name, models)
    return name if _is_codex(name) and name in models else None


def _split(model):
    tier = None
    for suffix, value in (("-ultrafast", "ultrafast"), ("-fast", "priority")):
        if model.endswith(suffix):
            model, tier = model.removesuffix(suffix), value
            break
    effort = next((e for e in ID_EFFORTS if model.endswith(f"-{e}")), None)
    return (model.removesuffix(f"-{effort}") if effort else model), effort, tier


def _body_tier(body):
    tier = str(body.get("service_tier") or "").strip().lower()
    tier = {"fast": "priority", "priority": "priority", "ultrafast": "ultrafast"}.get(tier)
    return tier or ("priority" if body.get("speed") == "fast" else None)


def normalize(body: dict, models: tuple[str, ...]) -> dict:
    """Return a Messages body stock CPA serves as the requested Codex id, or `body` itself."""
    requested = str(body.get("model") or "")
    model = requested[:-4] if requested.lower().endswith("[1m]") else requested
    if model in models:
        base, effort, tier = model, None, None
    else:
        base, effort, tier = _split(model)
    target = _resolve(base, models)
    if target is None:
        return body

    asked_tier = _body_tier(body)
    if tier and TIER_ORDER.index(tier) < TIER_ORDER.index(asked_tier):
        raise ValueError(f"{requested} asks for {tier} but the request asks for {asked_tier}")
    tier = tier or asked_tier
    if tier == "ultrafast" and target not in ULTRAFAST_MODELS:
        raise ValueError(f"{target} has no ultrafast tier")

    # Claude Code can send its session default (high) even for an explicit -medium model.
    out = {**body, "model": f"{target}({effort})" if effort else target}
    if tier != asked_tier or tier == "ultrafast" or body.get("service_tier") == "fast":
        out["service_tier"] = tier
    if tier == "ultrafast":
        out.pop("speed", None)  # stock lets speed=fast overwrite ultrafast with priority
    return body if out == body else out


def picker(models: tuple[str, ...]) -> list[str]:
    """`models` plus the family aliases and -fast / -ultrafast ids normalize() accepts."""
    codex = [m for m in models if _is_codex(m)]
    codex += [f for f in FAMILIES if _family_latest(f, models)]
    extra = [f"{m}{level}{speed}" for m in codex for level in ("", *(f"-{e}" for e in ID_EFFORTS))
             for speed in ("", "-fast", "-ultrafast")
             if speed != "-ultrafast" or _resolve(m, models) in ULTRAFAST_MODELS]
    return sorted(set(models) | set(codex) | set(extra))
