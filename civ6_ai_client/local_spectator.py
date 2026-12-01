"""Localhost-only pure Chinese spectator dashboard for Civ 6 Cloud AI Companion."""
from __future__ import annotations

import json
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from civ6_ai_client.civ6_locator import load_or_build_zh_dict


UI_HTML_PATH = Path(__file__).resolve().parent / "spectator_ui.html"
_TOKEN_RE = re.compile(
    r"\b(?:CIVILIZATION|LEADER|TECH|CIVIC|UNIT|BUILDING|DISTRICT|PROJECT|GOVERNMENT|POLICY|"
    r"GOVERNOR|IMPROVEMENT|BELIEF|RESOURCE|ERA|GREAT_PERSON_INDIVIDUAL|GREATWORK|VICTORY|"
    r"DIPLOMATIC_DELEGATION|RESIDENT_EMBASSY|DECLARE_FRIEND|RENEW_ALLIANCE|DENOUNCE|"
    r"SURPRISE_WAR|FORMAL_WAR|HOLY_WAR|LIBERATION_WAR|RECONQUEST_WAR|PROTECTORATE_WAR|"
    r"TERRITORIAL_WAR|COLONIAL_WAR)_[A-Z0-9_]+\b|\bLOC_[A-Z0-9_]+\b"
)


class SpectatorState:
    """Thread-safe Chinese translator + state store for pushed server spectator events."""

    def __init__(self, zh_map: dict[str, str] | None = None):
        self._lock = threading.Lock()
        self.zh_map = zh_map if zh_map is not None else load_or_build_zh_dict()
        self.state: dict[str, Any] = {
            "game_id": None,
            "turn": None,
            "status_zh": "等待连接",
            "mode_zh": "薄客户端",
            "used_usd": 0.0,
            "cap_usd": None,
            "players": [],
            "events": [],
            "victory": None,
            "budget_fallback": None,
            "fatal_error": None,
        }

    def tr(self, raw: str | None) -> str:
        if not raw:
            return ""
        s = str(raw)
        if s in self.zh_map:
            return self.zh_map[s]
        if s.startswith("CIVILIZATION_"):
            alt = s.removeprefix("CIVILIZATION_")
            if alt in self.zh_map:
                return self.zh_map[alt]
        return _TOKEN_RE.sub(lambda m: self.zh_map.get(m.group(0), m.group(0)), s)

    def push(self, event: dict[str, Any]) -> dict[str, Any]:
        kind = str(event.get("kind") or "")
        with self._lock:
            if "game_id" in event:
                self.state["game_id"] = event["game_id"]
            if "turn" in event and isinstance(event["turn"], int):
                self.state["turn"] = event["turn"]
            if "used_usd" in event and isinstance(event["used_usd"], (int, float)):
                self.state["used_usd"] = round(float(event["used_usd"]), 4)
            if "cap_usd" in event:
                self.state["cap_usd"] = event["cap_usd"]
            if "mode_zh" in event:
                self.state["mode_zh"] = str(event["mode_zh"])
            if "status_zh" in event:
                self.state["status_zh"] = str(event["status_zh"])

            if kind == "scoreboard":
                rows = []
                for p in event.get("players") or ():
                    pills = []
                    vp = p.get("victory_progress") or {}
                    if vp.get("science_stage"):
                        ly = vp.get("science_ly")
                        need = vp.get("science_need")
                        ly_txt = f" · {ly}/{need}光年" if isinstance(ly, (int, float)) and need else ""
                        pills.append(f"航天 {vp['science_stage']}/4{ly_txt}")
                    elif vp.get("spaceports"):
                        pills.append(f"宇航中心 {vp['spaceports']}")
                    if vp.get("tourism") is not None and vp.get("culture_need"):
                        pills.append(f"游客 {vp['tourism']}/{vp['culture_need']}")
                    if vp.get("dip_vp"):
                        pills.append(f"外交 {vp['dip_vp']}/20")
                    if vp.get("rel_conv"):
                        pills.append(f"宗教 {vp['rel_conv']}/{vp.get('rel_need', '?')}")
                    rows.append(
                        {
                            "id": p.get("id"),
                            "civ_zh": self.tr(p.get("civ")) or f"文明 {p.get('id')}",
                            "leader_zh": self.tr(p.get("leader")),
                            "role_zh": "真人" if p.get("is_human") else ("外部 AI" if p.get("is_external_ai") else "原版 AI"),
                            "score": p.get("score"),
                            "science": p.get("science"),
                            "culture": p.get("culture"),
                            "military": p.get("military"),
                            "victory_pills": pills,
                        }
                    )
                self.state["players"] = rows
            elif kind == "decision_event":
                text = self.tr(event.get("summary") or "")
                for item in event.get("items") or ():
                    t = self.tr(item)
                    if t and t not in text:
                        text = f"{text} · {t}" if text else t
                civ_zh = self.tr(event.get("civ")) or f"文明 {event.get('player_id')}"
                self.state["events"].append(
                    {
                        "turn": event.get("turn", self.state["turn"]),
                        "civ_zh": civ_zh,
                        "text_zh": text or "完成本回合决策",
                    }
                )
                if len(self.state["events"]) > 300:
                    self.state["events"] = self.state["events"][-300:]
            elif kind == "victory":
                v = dict(event.get("victory") or {})
                v["victory_zh"] = self.tr(v.get("victory_type") or v.get("victory_name"))
                winners = []
                for w in v.get("winners") or ():
                    winners.append(
                        dict(
                            w,
                            civ_zh=self.tr(w.get("civilization")),
                            leader_zh=self.tr(w.get("leader")),
                        )
                    )
                v["winners"] = winners
                self.state["victory"] = v
                self.state["status_zh"] = f"第 {v.get('turn')} 回合 · {v.get('victory_zh') or '胜利'}"
            elif kind == "budget_reached":
                self.state["budget_fallback"] = str(
                    event.get("message_zh") or "已触发预算软上限，外部 AI 已平滑移交原版 AI 接续。"
                )
                self.state["status_zh"] = "预算封顶（已交回原版 AI）"
            elif kind == "fatal_error":
                etype = str(event.get("error_type") or "ServerError")
                emsg = str(event.get("message") or "")
                self.state["fatal_error"] = f"{etype}: {emsg}" if emsg else etype
                self.state["status_zh"] = "云端异常（已中止）"
            return {"ok": True}

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            return json.loads(json.dumps(self.state, ensure_ascii=False))


def start_spectator_server(
    host: str = "127.0.0.1",
    port: int = 8765,
    state: SpectatorState | None = None,
) -> tuple[ThreadingHTTPServer, SpectatorState, threading.Thread]:
    st = state or SpectatorState()
    html_bytes = UI_HTML_PATH.read_bytes()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            if self.path in ("/", "/index.html"):
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(html_bytes)))
                self.end_headers()
                self.wfile.write(html_bytes)
                return
            if self.path == "/api/state":
                body = json.dumps(st.snapshot(), ensure_ascii=False).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            self.send_response(404)
            self.end_headers()

        def log_message(self, format: str, *args: Any) -> None:
            return

    httpd = ThreadingHTTPServer((host, int(port)), Handler)
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    return httpd, st, thread
