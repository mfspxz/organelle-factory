"""NVIDIA NIM adapter for the factory worker layer.

Uses the user-connected `custom.nvidia-nim` credential via the skill-creator
surrogate helper (never a raw key). OpenAI-compatible endpoint at
integrate.api.nvidia.com. Non-reasoning instruct models only; reasoning
models answer in `reasoning_content`, which this adapter refuses to use.
"""
from __future__ import annotations

import os

from ._http import AdapterError, extract_content, post_chat_completions
from ._limits import limiter_for

__all__ = ["AdapterError", "generate"]

HOST = "integrate.api.nvidia.com"
URL = "https://integrate.api.nvidia.com/v1/chat/completions"
CREDENTIAL = "custom.nvidia-nim"
# Overridable; must be a live non-reasoning instruct model on the account.
MODEL = os.environ.get("FACTORY_NVIDIA_MODEL", "meta/muse-glimmer-30b")


def generate(prompt: str, max_tokens: int, timeout_secs: int) -> str:
    """Call NVIDIA NIM chat completions. Hard timeout; raises on any failure."""
    if not prompt or not prompt.strip():
        raise AdapterError("nvidia: empty prompt refused")
    limiter_for("nvidia").acquire()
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
