"""Shared HTTP plumbing for factory LLM adapters.

All calls go through the skill-creator credential-surrogate helpers:
raw keys are never read, printed, or persisted. Only `hsurr:*` surrogate
values are attached, and only to the provider's allowed host.
"""
from __future__ import annotations

import json
import sys
import urllib.error
import urllib.request

sys.path.insert(0, "/opt/hatch/skills/skill-creator/bin")
from dynamic_credentials import (  # noqa: E402
    DynamicCredentialError,
    add_surrogate_to_request,
    read_json_response,
)

__all__ = [
    "AdapterError",
    "post_chat_completions",
    "extract_content",
]


class AdapterError(Exception):
    """Any provider-call failure: timeout, HTTP error, bad payload, auth."""


def post_chat_completions(
    url: str,
    credential: str,
    allowed_host: str,
    payload: dict,
    timeout_secs: int,
) -> dict:
    """POST an OpenAI-compatible /chat/completions request with a hard timeout.

    Raises AdapterError on timeout, HTTP failure, credential problems, or
    non-JSON responses. Never hangs past timeout_secs.
    """
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        method="POST",
        headers={"Content-Type": "application/json"},
    )
    try:
        add_surrogate_to_request(
            req, credential, entry_name="access_token", allowed_hosts=[allowed_host]
        )
    except DynamicCredentialError as e:
        raise AdapterError(f"credential attach failed for {credential}: {e}") from e
    try:
        with urllib.request.urlopen(req, timeout=max(1, int(timeout_secs))) as resp:
            return read_json_response(resp)
    except TimeoutError as e:
        raise AdapterError(f"request timed out after {timeout_secs}s: {url}") from e
    except urllib.error.HTTPError as e:
        body = ""
        try:
            body = e.read().decode("utf-8", "replace")[:500]
        except Exception:
            pass
        raise AdapterError(f"HTTP {e.code} from {url}: {body}") from e
    except urllib.error.URLError as e:
        raise AdapterError(f"connection failed for {url}: {e}") from e
    except (ValueError, KeyError) as e:
        raise AdapterError(f"bad response payload from {url}: {e}") from e


def extract_content(response: dict) -> str:
    """Pull the assistant's text out of a /chat/completions response.

    If the model leaked chain-of-thought into reasoning_content while
    leaving content empty, that is treated as a failure (documented
    DeepSeek behavior) rather than silently returned as code.
    """
    choices = response.get("choices") or []
    if not choices:
        raise AdapterError("response contained no choices")
    message = (choices[0] or {}).get("message") or {}
    content = message.get("content")
    if isinstance(content, str) and content.strip():
        return content
    if message.get("reasoning_content"):
        raise AdapterError(
            "provider returned reasoning_content with empty content "
            "(chain-of-thought leak); refusing to use as generated code"
        )
    raise AdapterError("response contained no usable content")
