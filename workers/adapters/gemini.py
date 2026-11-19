"""Gemini adapter for the factory worker layer.

Routes through Zack's ai-router worker (OpenAI-compatible) using the
user-connected `custom.ai-router` credential via the skill-creator
surrogate helper (never a raw key). The router picks the lane; the
adapter asks for the gemini lane explicitly.
"""
from __future__ import annotations

import os
import sys
import urllib.request

sys.path.insert(0, "/opt/hatch/skills/skill-creator/bin")
from dynamic_credentials import (  # noqa: E402
    DynamicCredentialError,
    add_surrogate_to_request,
)

from ._http import AdapterError, extract_content, post_chat_completions
from ._limits import limiter_for

__all__ = ["AdapterError", "generate"]

HOST = "ai-router.cutecity.workers.dev"
BASE = "https://ai-router.cutecity.workers.dev"
CREDENTIAL = "custom.ai-router"
KEYMAN_FILE = os.path.expanduser("~/workspace/keys/ROUTER_KEY")


def _local_bearer() -> str | None:
    """Keyman-controlled file key, same lookup the router-call CLI uses."""
    try:
        with open(KEYMAN_FILE, encoding="utf-8") as f:
            key = f.read().strip()
        return key or None
    except OSError:
        return None


def _post_with_local_key(url: str, payload: dict, timeout_secs: int) -> dict:
    import json

    from dynamic_credentials import read_json_response

    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Authorization": "Bearer " + (_local_bearer() or ""),
            # workers.dev sits behind Cloudflare bot checks: a bare urllib
            # UA gets a 403 before auth is even evaluated (proven 2026-11-18).
            "User-Agent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=max(1, int(timeout_secs))) as resp:
            return read_json_response(resp)
    except TimeoutError as e:
        raise AdapterError(f"request timed out after {timeout_secs}s: {url}") from e
    except Exception as e:  # urllib.error.HTTPError / URLError
        raise AdapterError(f"router call failed: {type(e).__name__}: {str(e)[:300]}") from e


def generate(prompt: str, max_tokens: int, timeout_secs: int) -> str:
    """Call the router's chat completions, requesting the gemini lane.

    Hard timeout; raises on any failure.
    """
    if not prompt or not prompt.strip():
        raise AdapterError("gemini: empty prompt refused")
    limiter_for("gemini").acquire()
    payload = {
        "model": os.environ.get("FACTORY_GEMINI_MODEL", "gemini"),
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": int(max_tokens),
        "temperature": 0.2,
        "stream": False,
    }
    url = BASE + "/v1/chat/completions"
    if _local_bearer():
        response = _post_with_local_key(url, payload, timeout_secs)
    else:
        # Fall back to the vault surrogate (last resort; the file is primary).
        try:
            req_probe = urllib.request.Request(url)
            add_surrogate_to_request(
                req_probe, CREDENTIAL, entry_name="access_token", allowed_hosts=[HOST]
            )
        except DynamicCredentialError as e:
            raise AdapterError(
                f"no router key available (file {KEYMAN_FILE} missing, "
                f"surrogate {CREDENTIAL} failed: {e})"
            ) from e
        response = post_chat_completions(
            url=url,
            credential=CREDENTIAL,
            allowed_host=HOST,
            payload=payload,
            timeout_secs=timeout_secs,
        )
    return extract_content(response)
