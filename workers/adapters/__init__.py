"""Factory LLM provider adapters."""
from . import deepseek, gemini, nvidia
from ._http import AdapterError
from ._limits import RateLimited

__all__ = ["deepseek", "gemini", "nvidia", "AdapterError", "RateLimited", "get"]

_PROVIDERS = {"deepseek": deepseek, "gemini": gemini, "nvidia": nvidia}


def get(name: str):
    """Return the adapter module for a provider name. Raises KeyError."""
    try:
        return _PROVIDERS[name]
    except KeyError:
        raise KeyError(
            f"unknown provider {name!r}; known: {sorted(_PROVIDERS)}"
        ) from None
