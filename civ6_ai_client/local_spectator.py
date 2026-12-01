"""Localhost-only pure Chinese spectator dashboard for Civ 6 Cloud AI Companion."""
from __future__ import annotations

import hmac
import json
import re
import secrets
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Callable

from civ6_ai_client import APP_NAME_ZH, __version__, package_root
from civ6_ai_client.asset_loader import has_protected_bundle, read_asset_bytes
from civ6_ai_client.civ6_locator import _UI_ACTION_ZH, load_or_build_zh_dict


UI_HTML_PATH = package_root() / "spectator_ui.html"
_TOKEN_RE = re.compile(
    r"\b(?:CIVILIZATION|LEADER|TECH|CIVIC|UNIT|BUILDING|DISTRICT|PROJECT|GOVERNMENT|POLICY|"
    r"GOVERNOR|IMPROVEMENT|BELIEF|RESOURCE|ERA|GREAT_PERSON_INDIVIDUAL|GREATWORK|VICTORY|WMD|"
    r"DIPLOACTION|DIPLOMATIC_DELEGATION|RESIDENT_EMBASSY|DECLARE_FRIEND|RENEW_ALLIANCE|DENOUNCE|"
    r"SURPRISE_WAR|FORMAL_WAR|HOLY_WAR|LIBERATION_WAR|RECONQUEST_WAR|PROTECTORATE_WAR|"
    r"TERRITORIAL_WAR|COLONIAL_WAR)_[A-Z0-9_]+\b|\bLOC_[A-Z0-9_]+\b"
)


class _CachedTemplate:
    """Thread-safe HTML cache (in-memory vault when compiled, mtime-invalidated in source mode)."""

    def __init__(self, path: Path, asset_rel: str = "spectator_ui.html") -> None:
        self._path = path
        self._asset_rel = asset_rel
        self._lock = threading.Lock()
        self._mtime_ns: int = -1
        self._size: int = -1
        self._raw: bytes = b""

    def read_bytes(self) -> bytes:
        if has_protected_bundle():
            with self._lock:
                if not self._raw:
                    self._raw = read_asset_bytes(self._asset_rel)
                return self._raw
        st = self._path.stat()
        with self._lock:
            if st.st_mtime_ns != self._mtime_ns or st.st_size != self._size:
                self._raw = self._path.read_bytes()
                self._mtime_ns = st.st_mtime_ns
                self._size = st.st_size
            return self._raw


def _build_local_csp(nonce: str) -> str:
    return (
        f"default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; "
        "img-src 'self' data:; connect-src 'self'; font-src 'self'; "
        "base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    )


def _etag_matches(if_none_match: str, etag: str) -> bool:
    raw = (if_none_match or "").strip()
    if not raw:
        return False
    if raw == "*":
        return True
    target = etag.strip()
    for part in raw.split(","):
        cand = part.strip()
        if cand.startswith("W/"):
            cand = cand[2:].strip()
        if cand == target:
            return True
    return False


class SpectatorState:
    """Thread-safe Chinese translator + state store for pushed server spectator events."""

    def __init__(self, zh_map: dict[str, str] | None = None, *, async_zh_load: bool = False):
        self._lock = threading.Lock()
        self._rev: int = 1
        self._cached_rev: int = 0
        self._cached_json: bytes = b""
        start_async = False
        if zh_map is not None:
            self.zh_map = zh_map
        elif async_zh_load:
            self.zh_map = dict(_UI_ACTION_ZH)
            start_async = True
        else:
            self.zh_map = load_or_build_zh_dict()
        self.state: dict[str, Any] = {
            "rev": 1,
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
        if start_async:
            threading.Thread(target=self._load_zh_async, name="civ6-zh-dict", daemon=True).start()

    def _bump_rev_locked(self) -> None:
        self._rev += 1
        self.state["rev"] = self._rev

    def _load_zh_async(self) -> None:
        try:
            loaded = load_or_build_zh_dict()
        except Exception:
            return
        with self._lock:
            self.zh_map = loaded
            g = self.state.get("game")
            if isinstance(g, dict) and isinstance(g.get("players"), list):
                retranslated = []
                for p in g["players"]:
                    if isinstance(p, dict):
                        row = dict(p)
                        row["civ_zh"] = self.tr(row.get("civ")) or f"文明 {row.get('id')}"
                        row["leader_zh"] = self.tr(row.get("leader"))
                        retranslated.append(row)
                self.state["game"] = dict(g, players=retranslated)
            self._bump_rev_locked()
        self._cached_json = b""

    def update_control(self, **fields: Any) -> None:
        with self._lock:
            changed = False
            for k, v in fields.items():
                if k == "game" and isinstance(v, dict):
                    translated = []
                    for p in v.get("players") or ():
                        row = dict(p)
                        row.setdefault("civ_zh", self.tr(row.get("civ")) or f"文明 {row.get('id')}")
                        row.setdefault("leader_zh", self.tr(row.get("leader")))
                        translated.append(row)
                    new_val: Any = dict(v, players=translated)
                else:
                    new_val = v
                if k not in self.state or self.state[k] != new_val:
                    self.state[k] = new_val
                    changed = True
            if changed:
                self._bump_rev_locked()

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
            self._bump_rev_locked()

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
                            "role_zh": "玩家自己" if p.get("is_human") else ("外部 AI" if p.get("is_external_ai") else "原版 AI"),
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
                self._bump_rev_locked()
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
                self._bump_rev_locked()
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
            self._bump_rev_locked()
            return {"ok": True}

    def serialized_snapshot(self) -> tuple[int, bytes]:
        with self._lock:
            if self._cached_rev != self._rev or not self._cached_json:
                self.state["rev"] = self._rev
                self._cached_json = json.dumps(self.state, ensure_ascii=False).encode("utf-8")
                self._cached_rev = self._rev
            return self._rev, self._cached_json

    def snapshot(self) -> dict[str, Any]:
        _, raw = self.serialized_snapshot()
        return json.loads(raw.decode("utf-8"))


def start_spectator_server(
    host: str = "127.0.0.1",
    port: int = 8765,
    state: SpectatorState | None = None,
    action_handler: Callable[[str, dict[str, Any]], dict[str, Any]] | None = None,
) -> tuple[ThreadingHTTPServer, SpectatorState, threading.Thread]:
    st = state or SpectatorState()
    html_tpl = _CachedTemplate(UI_HTML_PATH)
    csrf_token = secrets.token_urlsafe(24)

    class Handler(BaseHTTPRequestHandler):
        def _bound_port(self) -> int:
            return int(self.server.server_address[1])

        def _allowed_hosts(self) -> set[str]:
            p = self._bound_port()
            hosts = {f"127.0.0.1:{p}", f"localhost:{p}", f"[::1]:{p}"}
            if p == 80:
                hosts.update({"127.0.0.1", "localhost", "[::1]"})
            return hosts

        def _allowed_origins(self) -> set[str]:
            p = self._bound_port()
            origins = {f"http://127.0.0.1:{p}", f"http://localhost:{p}", f"http://[::1]:{p}"}
            if p == 80:
                origins.update({"http://127.0.0.1", "http://localhost", "http://[::1]"})
            return origins

        def _send_security_headers(self, *, csp: str | None = None) -> None:
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("X-Frame-Options", "DENY")
            self.send_header("Referrer-Policy", "no-referrer")
            self.send_header("Permissions-Policy", "camera=(), microphone=(), geolocation=()")
            self.send_header("Cache-Control", "no-store")
            if csp:
                self.send_header("Content-Security-Policy", csp)

        def _send_json(self, code: int, obj: Any, *, extra_headers: dict[str, str] | None = None) -> None:
            body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self._send_security_headers()
            for hk, hv in (extra_headers or {}).items():
                self.send_header(hk, hv)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _validate_request(self, *, is_post: bool) -> tuple[int, str] | None:
            host_hdr = (self.headers.get("Host") or "").strip().lower()
            if host_hdr not in self._allowed_hosts():
                return 403, "Invalid Host header"
            sfs = (self.headers.get("Sec-Fetch-Site") or "").strip().lower()
            if sfs and sfs not in {"same-origin", "none"}:
                return 403, "Cross-site request blocked"
            allowed_origins = self._allowed_origins()
            origin = (self.headers.get("Origin") or "").strip().lower()
            if origin:
                if origin not in allowed_origins:
                    return 403, "Invalid Origin header"
            elif is_post and self.headers.get("Referer"):
                rp = urllib.parse.urlsplit((self.headers.get("Referer") or "").strip())
                ref_origin = f"{rp.scheme.lower()}://{rp.netloc.lower()}" if rp.scheme and rp.netloc else ""
                if ref_origin not in allowed_origins:
                    return 403, "Invalid Referer header"
            if is_post:
                ctype = (self.headers.get("Content-Type") or "").split(";", 1)[0].strip().lower()
                if ctype != "application/json":
                    return 415, "Content-Type must be application/json"
                presented = (self.headers.get("X-Civ6-CSRF") or "").strip()
                if not presented or not hmac.compare_digest(presented.encode("utf-8"), csrf_token.encode("utf-8")):
                    return 403, "Invalid or missing X-Civ6-CSRF token"
            return None

        def do_GET(self):  # noqa: N802
            err = self._validate_request(is_post=False)
            if err is not None:
                self._send_json(err[0], {"ok": False, "error": err[1]})
                return
            parsed = urllib.parse.urlsplit(self.path)
            path = parsed.path or "/"
            raw_qs = urllib.parse.parse_qs(parsed.query)
            qs = {k: v[0] for k, v in raw_qs.items() if v}

            if path in ("/", "/index.html"):
                nonce = secrets.token_urlsafe(16)
                body = (
                    html_tpl.read_bytes()
                    .replace(b"__CSP_NONCE__", nonce.encode("ascii"))
                    .replace(b"__LOCAL_CSRF__", csrf_token.encode("ascii"))
                )
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self._send_security_headers(csp=_build_local_csp(nonce))
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

            if path == "/api/state":
                since_rev: int | None = None
                if "since_rev" in qs:
                    try:
                        since_rev = int(qs["since_rev"].strip(), 10)
                        if since_rev < 0:
                            raise ValueError
                    except ValueError:
                        self._send_json(400, {"ok": False, "error": "Invalid since_rev"})
                        return
                rev, raw_body = st.serialized_snapshot()
                etag = f'"rev-{rev}"'
                if _etag_matches(self.headers.get("If-None-Match") or "", etag) or (
                    since_rev is not None and since_rev == rev
                ):
                    self.send_response(304)
                    self._send_security_headers()
                    self.send_header("ETag", etag)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self._send_security_headers()
                self.send_header("ETag", etag)
                self.send_header("Content-Length", str(len(raw_body)))
                self.end_headers()
                self.wfile.write(raw_body)
                return

            self._send_json(404, {"ok": False, "error": "Not Found"})

        def do_POST(self):  # noqa: N802
            err = self._validate_request(is_post=True)
            if err is not None:
                self._send_json(err[0], {"ok": False, "error": err[1]})
                return
            path = urllib.parse.urlsplit(self.path).path or "/"
            if action_handler is None or not path.startswith("/api/"):
                self._send_json(404, {"ok": False, "error": "Unknown route"})
                return
            try:
                clen_raw = self.headers.get("Content-Length")
                clen = int(clen_raw) if clen_raw is not None else 0
                if clen < 0 or clen > 65536:
                    self._send_json(413, {"ok": False, "error": "Payload too large"})
                    return
                raw = self.rfile.read(clen) if clen > 0 else b"{}"
                if clen > 0 and len(raw) < clen:
                    self._send_json(400, {"ok": False, "error": "Incomplete request body"})
                    return
                payload = json.loads(raw.decode("utf-8")) if raw else {}
                if not isinstance(payload, dict):
                    raise ValueError("Request body must be a JSON object")
                res = action_handler(path, payload)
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
    httpd.csrf_token = csrf_token  # type: ignore[attr-defined]
    thread = threading.Thread(target=httpd.serve_forever, name="civ6-spectator", daemon=True)
    thread.start()
    return httpd, st, thread
