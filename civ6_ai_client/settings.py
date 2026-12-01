"""Local non-secret settings store for h2o的文明6外接AI（客户端）."""
from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

from civ6_ai_client import DEFAULT_SERVER_URL


def settings_dir() -> Path:
    local_app = os.environ.get("LOCALAPPDATA", "")
    if local_app:
        return Path(local_app) / "h2o-civ6-ai"
    return Path.home() / ".config" / "h2o-civ6-ai"


def settings_path() -> Path:
    return settings_dir() / "settings.json"


def default_settings() -> dict[str, Any]:
    return {
        "server_url": DEFAULT_SERVER_URL,
        "token": "",
        "remember_token": True,
        "map_mode": "fog",
    }


def load_settings(path: Path | None = None) -> dict[str, Any]:
    target = path or settings_path()
    base = default_settings()
    if not target.is_file():
        return base
    raw = json.loads(target.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"Corrupt client settings file {target}")
    for k in base:
        if k in raw:
            base[k] = raw[k]
    return base


def save_settings(data: dict[str, Any], path: Path | None = None) -> dict[str, Any]:
    target = path or settings_path()
    merged = default_settings()
    merged.update({k: data[k] for k in merged if k in data})
    if not merged.get("remember_token"):
        persisted = dict(merged, token="")
    else:
        persisted = dict(merged)
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(persisted, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(target)
    return merged
