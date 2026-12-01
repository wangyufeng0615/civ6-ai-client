"""Localhost-only pure Chinese spectator dashboard for Civ 6 Cloud AI Companion."""
from __future__ import annotations

import json
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Callable

from civ6_ai_client import APP_NAME_ZH, __version__, package_root
from civ6_ai_client.civ6_locator import load_or_build_zh_dict


UI_HTML_PATH = package_root() / "spectator_ui.html"
_TOKEN_RE = re.compile(
    r"\b(?:CIVILIZATION|LEADER|TECH|CIVIC|UNIT|BUILDING|DISTRICT|PROJECT|GOVERNMENT|POLICY|"
    r"GOVERNOR|IMPROVEMENT|BELIEF|RESOURCE|ERA|GREAT_PERSON_INDIVIDUAL|GREATWORK|VICTORY|WMD|"
    r"DIPLOACTION|DIPLOMATIC_DELEGATION|RESIDENT_EMBASSY|DECLARE_FRIEND|RENEW_ALLIANCE|DENOUNCE|"
    r"SURPRISE_WAR|FORMAL_WAR|HOLY_WAR|LIBERATION_WAR|RECONQUEST_WAR|PROTECTORATE_WAR|"
    r"TERRITORIAL_WAR|COLONIAL_WAR)_[A-Z0-9_]+\b|\bLOC_[A-Z0-9_]+\b"
)


class SpectatorState:
    """Thread-safe Chinese translator + state store for pushed server spectator events."""

    def __init__(self, zh_map: dict[str, str] | None = None):
        self._lock = threading.Lock()
        self.zh_map = zh_map if zh_map is not None else load_or_build_zh_dict()
        self.state: dict[str, Any] = {
            "app_name": APP_NAME_ZH,
            "app_version": __version__,
            "server_url": "",
            "token_configured": False,
            "remember_token": True,
            "map_mode": "fog",
            "account": None,
            "bootstrap": None,
            "update": {"available": False, "required": False, "current_version": __version__, "latest_version": __version__},
            "game": {"status": "not_running", "turn": None, "game_id": None, "players": []},
            "running": False,
            "selected_players": [],
            "game_id": None,
            "turn": None,
            "status_zh": "等待连接",
            "mode_zh": "薄客户端",
            "used_usd": 0.0,
            "cap_usd": None,
            "players": [],
            "scoreboard_history": [],
            "events": [],
            "plans": [],
            "s1_stats": {"waves": 0, "actions": 0, "total_latency_ms": 0, "categories": {}},
            "victory": None,
            "budget_fallback": None,
            "fatal_error": None,
        }

    def update_control(self, **fields: Any) -> None:
        with self._lock:
            for k, v in fields.items():
                if k == "game" and isinstance(v, dict):
                    translated = []
                    for p in v.get("players") or ():
                        row = dict(p)
                        row.setdefault("civ_zh", self.tr(row.get("civ")) or f"文明 {row.get('id')}")
                        row.setdefault("leader_zh", self.tr(row.get("leader")))
                        translated.append(row)
                    gcopy = dict(v, players=translated)
                    self.state["game"] = gcopy
                else:
                    self.state[k] = v

    def reset_session_view(self, status_zh: str = "已就绪") -> None:
        with self._lock:
            self.state["turn"] = None
            self.state["used_usd"] = 0.0
            self.state["cap_usd"] = None
            self.state["players"] = []
            self.state["scoreboard_history"] = []
            self.state["events"] = []
            self.state["plans"] = []
            self.state["s1_stats"] = {"waves": 0, "actions": 0, "total_latency_ms": 0, "categories": {}}
            self.state["victory"] = None
            self.state["budget_fallback"] = None
            self.state["fatal_error"] = None
            self.state["status_zh"] = status_zh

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
                t_val = event.get("turn", self.state["turn"])
                if isinstance(t_val, int):
                    snap_row = {
                        "turn": t_val,
                        "players": [
                            {
                                "id": r["id"],
                                "civ_zh": r["civ_zh"],
                                "role_zh": r["role_zh"],
                                "score": r["score"],
                                "science": r["science"],
                                "culture": r["culture"],
                                "military": r["military"],
                            }
                            for r in rows
                        ],
                    }
                    hist = self.state["scoreboard_history"]
                    if hist and hist[-1].get("turn") == t_val:
                        hist[-1] = snap_row
                    else:
                        hist.append(snap_row)
                    if len(hist) > 120:
                        self.state["scoreboard_history"] = hist[-120:]
            elif kind == "decision_event":
                text = self.tr(event.get("summary") or "")
                for item in event.get("items") or ():
                    t = self.tr(item)
                    if t and t not in text:
                        text = f"{text} · {t}" if text else t
                steps_zh: list[dict[str, Any]] = []
                cats = self.state["s1_stats"]["categories"]
                for s in event.get("steps") or ():
                    if not isinstance(s, dict):
                        continue
                    cat = str(s.get("category") or "govern")
                    cats[cat] = int(cats.get(cat, 0)) + 1
                    steps_zh.append(
                        {
                            "category": cat,
                            "cat_zh": str(s.get("cat_zh") or "操作"),
                            "detail": self.tr(str(s.get("detail") or "")),
                            "status": str(s.get("status") or ""),
                            "status_zh": str(s.get("status_zh") or "已处理"),
                        }
                    )
                lat = int(event.get("latency_ms") or 0)
                act_n = int(event.get("actions_executed") or len(steps_zh))
                self.state["s1_stats"]["waves"] += 1
                self.state["s1_stats"]["actions"] += act_n
                self.state["s1_stats"]["total_latency_ms"] += lat

                civ_zh = self.tr(event.get("civ")) or str(event.get("civ_zh") or f"文明 {event.get('player_id')}")
                leader_zh = self.tr(event.get("leader")) or str(event.get("leader_zh") or "")
                summary_zh = text or "完成本回合决策"
                self.state["events"].append(
                    {
                        "turn": event.get("turn", self.state["turn"]),
                        "player_id": event.get("player_id"),
                        "civ_zh": civ_zh,
                        "leader_zh": leader_zh,
                        "wave": event.get("wave"),
                        "latency_ms": lat,
                        "slots_evaluated": event.get("slots_evaluated"),
                        "slots_skipped": event.get("slots_skipped"),
                        "actions_executed": act_n,
                        "end_turn_confidence": event.get("end_turn_confidence"),
                        "steps": steps_zh,
                        "plan_headline": self.tr(str(event.get("plan_headline") or "")),
                        "end_turn": bool(event.get("end_turn")),
                        "text_zh": summary_zh,
                    }
                )
                if len(self.state["events"]) > 300:
                    self.state["events"] = self.state["events"][-300:]
                return {"ok": True, "translated": {"summary_zh": summary_zh, "steps_zh": steps_zh}}
            elif kind == "plan_update":
                civ_zh = self.tr(event.get("civ")) or str(event.get("civ_zh") or f"文明 {event.get('player_id')}")
                leader_zh = self.tr(event.get("leader")) or str(event.get("leader_zh") or "")
                gr = dict(event["gold_reserve"]) if isinstance(event.get("gold_reserve"), dict) else None
                if gr and gr.get("reason"):
                    gr["reason"] = self.tr(str(gr["reason"]))
                wp = dict(event["war_prep"]) if isinstance(event.get("war_prep"), dict) else None
                if wp and wp.get("note"):
                    wp["note"] = self.tr(str(wp["note"]))
                tr_plan = {
                    "headline_zh": self.tr(str(event.get("headline_zh") or "")),
                    "inner_monologue_zh": self.tr(str(event.get("inner_monologue_zh") or event.get("strategy") or "")),
                    "victory_path": self.tr(str(event.get("victory_path") or "")),
                    "diplomatic_stance": self.tr(str(event.get("diplomatic_stance") or "")),
                    "strategy": self.tr(str(event.get("strategy") or "")),
                    "assessment": self.tr(str(event.get("assessment") or "")),
                    "research_plan": self.tr(str(event.get("research_plan") or "")),
                    "civic_plan": self.tr(str(event.get("civic_plan") or "")),
                    "spending_plan": self.tr(str(event.get("spending_plan") or "")),
                    "diplomacy_plan": self.tr(str(event.get("diplomacy_plan") or "")),
                    "priorities": [self.tr(str(x)) for x in (event.get("priorities") or ())[:6]],
                    "gold_reserve": gr,
                    "war_prep": wp,
                }
                self.state["plans"].append(
                    {
                        "turn": event.get("turn", self.state["turn"]),
                        "player_id": event.get("player_id"),
                        "civ_zh": civ_zh,
                        "leader_zh": leader_zh,
                        "review_after_turns": event.get("review_after_turns"),
                        **tr_plan,
                    }
                )
                if len(self.state["plans"]) > 100:
                    self.state["plans"] = self.state["plans"][-100:]
                return {"ok": True, "translated": tr_plan}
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
    action_handler: Callable[[str, dict[str, Any]], dict[str, Any]] | None = None,
) -> tuple[ThreadingHTTPServer, SpectatorState, threading.Thread]:
    st = state or SpectatorState()
    html_bytes = UI_HTML_PATH.read_bytes()

    class Handler(BaseHTTPRequestHandler):
        def _send_json(self, code: int, obj: Any) -> None:
            body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):  # noqa: N802
            if self.path in ("/", "/index.html"):
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("X-Content-Type-Options", "nosniff")
                self.send_header("Content-Length", str(len(html_bytes)))
                self.end_headers()
                self.wfile.write(html_bytes)
                return
            if self.path == "/api/state":
                self._send_json(200, st.snapshot())
                return
            self.send_response(404)
            self.end_headers()

        def do_POST(self):  # noqa: N802
            if action_handler is None or not self.path.startswith("/api/"):
                self._send_json(404, {"ok": False, "error": "Unknown route"})
                return
            try:
                clen = int(self.headers.get("Content-Length") or 0)
                if clen < 0 or clen > 65536:
                    self._send_json(413, {"ok": False, "error": "Payload too large"})
                    return
                raw = self.rfile.read(clen) if clen > 0 else b"{}"
                payload = json.loads(raw.decode("utf-8")) if raw else {}
                if not isinstance(payload, dict):
                    raise ValueError("Request body must be a JSON object")
                res = action_handler(self.path, payload)
                self._send_json(200, res)
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})

        def log_message(self, format: str, *args: Any) -> None:
            return

    try:
        httpd = ThreadingHTTPServer((host, int(port)), Handler)
    except OSError:
        if int(port) == 0:
            raise
        httpd = ThreadingHTTPServer((host, 0), Handler)
    thread = threading.Thread(target=httpd.serve_forever, name="civ6-spectator", daemon=True)
    thread.start()
    return httpd, st, thread
