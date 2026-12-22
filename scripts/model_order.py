"""The one display order of model lists: the /model menu and the dashboard."""

import re

GROUPS = [
    (5, r"nvidia|nemotron|^openrouter"),
    (3, r"^(cursor|grok|composer)"),
    (0, r"^(claude-|anthropic$|(opus|sonnet|haiku|fable|mythos)\b)"),
    (1, r"^(gpt-|codex|(astra|sol|luna|terra)\b)"),
    (2, r"^(gemini|agy)"),
]


def model_rank(name):
    """Sort key for a model id or backend name: Claude, OpenAI, Gemini, Grok/Cursor, the rest, NVIDIA/OpenRouter."""
    return next((rank for rank, pattern in GROUPS if re.search(pattern, name, re.IGNORECASE)), 4)
