"""DeepSeek adapter for the factory worker layer.

Uses the user-connected `custom.deepseek` credential via the skill-creator
surrogate helper (never a raw key). Non-reasoning chat model only:
the reasoning models (`deepseek-v4-pro`, `deepseek-flash`) are documented
to leak chain-of-thought into stdout and are NOT used here.
"""
from __future__ import annotations

import os

from ._http import AdapterError, extract_content, post_chat_completions
from ._limits import limiter_for

__all__ = ["AdapterError", "generate"]

HOST = "api.deepseek.com"
URL = "https://api.deepseek.com/v1/chat/completions"
CREDENTIAL = "custom.deepseek"
MODEL = os.environ.get("FACTORY_DEEPSEEK_MODEL", "deepseek-chat")


def generate(prompt: str, max_tokens: int, timeout_secs: int) -> str:
    """Call DeepSeek chat completions. Hard timeout; raises on any failure."""
    if not prompt or not prompt.strip():
        raise AdapterError("deepseek: empty prompt refused")
    limiter_for("deepseek").acquire()
    response = post_chat_completions(
        url=URL,
        credential=CREDENTIAL,
        allowed_host=HOST,
        payload={
            "model": MODEL,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": int(max_tokens),
            "temperature": 0.2,
            "stream": False,
        },
        timeout_secs=timeout_secs,
    )
    return extract_content(response)
