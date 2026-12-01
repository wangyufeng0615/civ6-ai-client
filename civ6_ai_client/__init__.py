"""Auditable MIT thin client for Civilization VI Cloud AI Companion."""
from __future__ import annotations

import sys
from pathlib import Path

__all__ = ["APP_NAME_ZH", "DEFAULT_SERVER_URL", "__version__", "package_root"]

__version__ = "0.2.3"
APP_NAME_ZH = "h2o的文明6外接AI（客户端）"
DEFAULT_SERVER_URL = "https://civ6.wangyufeng.org"


def package_root() -> Path:
    """Return directory containing `civ6_ai_client` package data (source or PyInstaller _MEIPASS)."""
    meipass = getattr(sys, "_MEIPASS", None)
    if meipass:
        cand = Path(meipass) / "civ6_ai_client"
        if cand.is_dir():
            return cand
    return Path(__file__).resolve().parent
