"""Offline preview server for assets/spectator_ui.html with a simulated /api/state.

Usage:
    python scripts/preview_ui.py [--port 8791]
Open http://127.0.0.1:8791/ ; switch scenarios with /mock/<name>:
    fresh, menu, notuner, picker, live, live8, reconnect, finished, update
"""
import argparse
import json
import random
import secrets
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HTML = Path(__file__).resolve().parents[1] / "assets" / "spectator_ui.html"
LOCK = threading.Lock()

CIVS = [
    (0, "中国", "秦始皇", True),
    (1, "巴西", "佩德罗二世", False),
    (2, "澳大利亚", "约翰·柯廷", False),
    (3, "格鲁吉亚", "塔玛尔", False),
    (4, "日本", "北条时宗", False),
    (5, "德国", "腓特烈·巴巴罗萨", False),
    (6, "苏美尔", "吉尔伽美什", False),
    (7, "刚果", "姆本巴", False),
]
HOSTED = [1, 2, 3]
STEPS = [
    ("build", "城市建设", "里约热内卢 开始建造 学院"),
    ("research", "科研", "研究 教育"),
    ("military", "军事", "弩手 移动到 (31, 18) 并驻守"),
    ("economy", "经济", "建造者 在 (29, 20) 改良 种植园"),
    ("civic", "市政", "研究 中世纪集市"),
    ("diplomacy", "外交", "向 日本 派遣代表团"),
    ("govern", "内政", "替换政策卡：自然哲学"),
    ("build", "城市建设", "悉尼 购买 建造者（-230 金）"),
]

S = {}


def base_state():
    return {
        "rev": 1, "app_version": "0.0.25", "server_url": "https://civ6.wangyufeng.org",
        "token_configured": False, "map_mode": "fog", "account": None,
        "bootstrap": None,
        "update": {"available": False, "required": False, "current_version": "0.0.25", "latest_version": "0.0.25"},
        "game": {"status": "not_running", "turn": None, "game_id": None, "players": []},
        "match_prefs": None, "running": False, "game_id": None, "turn": None,
        "status_zh": "等待连接", "mode_zh": "薄客户端", "used_usd": 0.0, "cap_usd": None,
        "players": [], "scoreboard_history": [], "events": [], "plans": [], "deep_thinking": {},
        "s1_stats": {"waves": 0, "actions": 0, "total_latency_ms": 0, "categories": {}},
        "victory": None, "budget_fallback": None, "fatal_error": None,
    }


def game_players(turn=48):
    out = []
    for pid, civ, leader, human in CIVS:
        out.append({"id": pid, "civ_zh": civ, "leader_zh": leader, "human": human, "alive": True,
                    "score": 40 + pid * 13 + turn})
    return out


def sb_row(pid, turn):
    _, civ, leader, human = CIVS[pid]
    ext = pid in HOSTED
    k = 1.0 + (0.35 if ext else 0) + pid * 0.04
    row = {
        "id": pid, "civ_zh": civ, "leader_zh": leader,
        "role_zh": "外部 AI" if ext else ("真人" if human else "原版 AI"),
        "score": int(turn * 3.1 * k + 20), "science": round(turn * 0.9 * k, 1),
        "culture": round(turn * 0.7 * (2 - k / 1.4), 1), "military": int(turn * 8 * k + 40),
        "victory_pills": [],
    }
    if ext and turn > 30:
        row["victory_pills"] = ["游客 %d/%d" % (turn // 6, 40), "宗教 1/7"] if pid == 1 else ["航天 0/4"]
    return row


def ingame():
    s = S
    s["token_configured"] = True
    s["account"] = {"label": "内测 alan", "remaining_usd": 18.42}
    s["game"] = {"status": "ingame_ready", "turn": 48, "game_id": "a91f3c", "players": game_players()}


def live(turn=48, waves=True):
    ingame()
    s = S
    s.update(running=True, game_id="a91f3c", turn=turn, status_zh="已托管 3 个 AI 文明",
             mode_zh="云端配额托管", used_usd=0.4213, cap_usd=5.0)
    s["scoreboard_history"] = [{"turn": t, "players": [sb_row(p, t) for p in range(8)]} for t in range(1, turn + 1)]
    s["players"] = s["scoreboard_history"][-1]["players"]
    s["events"], s["plans"] = [], []
    s["s1_stats"] = {"waves": 0, "actions": 0, "total_latency_ms": 0, "categories": {}}
    for t in range(max(1, turn - 6), turn):
        for pid in HOSTED:
            for w in (1, 2):
                add_event(t, pid, w, end=(w == 2))
    for t in range(6, turn, 12):
        for pid in HOSTED:
            add_plan(t, pid)
    s["deep_thinking"] = {"3": {"turn": turn, "since_ms": int(time.time() * 1000) - 14000}}


def add_event(turn, pid, wave, end=False):
    s = S
    n = random.randint(1, 5)
    steps = []
    for st in random.sample(STEPS, n):
        status, status_zh = ("verified", "已生效")
        r = random.random()
        if r < 0.08:
            status, status_zh = ("failed", "执行失败")
        elif r < 0.15:
            status, status_zh = ("skipped", "已跳过")
        steps.append({"category": st[0], "cat_zh": st[1], "detail": st[2], "status": status, "status_zh": status_zh})
    if end:
        steps.append({"category": "turn_end", "cat_zh": "结束回合", "detail": "结束本回合", "status": "verified", "status_zh": "已生效"})
    lat = random.randint(900, 3800)
    _, civ, leader, _ = CIVS[pid]
    s["events"].append({"turn": turn, "player_id": pid, "civ_zh": civ, "leader_zh": leader, "wave": wave,
                        "latency_ms": lat, "slots_evaluated": random.randint(4, 16), "actions_executed": len(steps),
                        "steps": steps, "end_turn": end, "text_zh": "", "at_ms": int(time.time() * 1000)})
    s["events"] = s["events"][-300:]
    st1 = s["s1_stats"]
    st1["waves"] += 1
    st1["actions"] += len(steps)
    st1["total_latency_ms"] += lat
    for x in steps:
        st1["categories"][x["category"]] = st1["categories"].get(x["category"], 0) + 1


def add_plan(turn, pid):
    S.get("deep_thinking", {}).pop(str(pid), None)
    _, civ, leader, _ = CIVS[pid]
    S["plans"].append({
        "turn": turn, "player_id": pid, "civ_zh": civ, "leader_zh": leader,
        "headline_zh": "先稳住北线，再用剧院广场把文化拉开" if pid == 1 else "专注学院与港口，三十回合内进入工业时代",
        "inner_monologue_zh": "日本在北边集结了三支弩手，但他们的金币不够支撑长期战争。我会先把边境两座城的城墙修好，"
                              "同时让里约继续出巨作。只要撑过这十回合，文化差距就会拉开到对方追不上的程度。",
        "victory_path": "culture" if pid == 1 else "science",
        "diplomatic_stance": "与德国维持友好，提防日本",
        "war_prep": {"stage": "DENOUNCE_AND_STAGE", "note": "目标京都"} if pid == 3 else {"stage": "NONE"},
        "gold_reserve": {"amount": 300, "reason": "紧急购买城墙"} if pid == 1 else None,
        "priorities": ["剧院广场", "城墙", "商路"],
        "assessment": "军力排名第三，科研第二，北线有压力。",
        "research_plan": "教育 → 天文学 → 印刷术",
        "civic_plan": "人文主义 → 外交服务",
        "spending_plan": "金币优先买建造者和城墙",
        "diplomacy_plan": "向德国提议开放边境，拒绝日本的任何交易",
        "memory_notes_zh": ["T22 日本背刺过一次，不可信任", "格鲁吉亚宗教扩张很快"],
    })


def set_mode(m):
    S.clear()
    S.update(base_state())
    S["_mode"] = m
    HOSTED[:] = [1, 2, 3, 4, 5, 6, 7] if m == "live8" else [1, 2, 3]
    if m == "live8":
        m = "live"
    if m == "menu":
        S["token_configured"] = True
        S["account"] = {"label": "内测 alan", "remaining_usd": 18.42}
        S["game"]["status"] = "menu"
    elif m == "notuner":
        S["token_configured"] = True
        S["game"] = {"status": "running_no_tuner", "tuner_option": "disabled", "players": []}
    elif m == "picker":
        ingame()
    elif m == "update":
        ingame()
        S["update"] = {"available": True, "required": True, "current_version": "0.0.25", "latest_version": "0.0.26",
                       "auto_state": "idle", "release_notes_zh": "修复外交界面残留"}
    elif m in ("live", "reconnect"):
        live()
        if m == "reconnect":
            S["status_zh"] = "网络波动，正在自动重连 (2/5)..."
    elif m == "finished":
        live(159)
        S["running"] = False
        S["victory"] = {"won": True, "turn": 159, "victory_zh": "科技胜利",
                        "winners": [{"civ_zh": "澳大利亚", "leader_zh": "约翰·柯廷"}]}
        S["status_zh"] = "第 159 回合 · 科技胜利"
    S["rev"] = int(time.time() * 1000) % 10_000_000


def bump():
    S["rev"] += 1


def ticker():
    pending = {}
    while True:
        time.sleep(1)
        with LOCK:
            if not S.get("running") or S.get("_mode") == "reconnect":
                continue
            turn = S["turn"]
            if S["deep_thinking"] and random.random() < 0.07:
                add_plan(S["turn"], int(next(iter(S["deep_thinking"]))))
                bump()
            if random.random() < 0.22:
                done = {e["player_id"] for e in S["events"] if e["turn"] == turn and e["end_turn"]}
                todo = [p for p in HOSTED if p not in done]
                if not todo:
                    S["turn"] = turn + 1
                    S["game"]["turn"] = turn + 1
                    hist = S["scoreboard_history"]
                    hist.append({"turn": turn + 1, "players": [sb_row(p, turn + 1) for p in range(8)]})
                    S["players"] = hist[-1]["players"]
                    S["used_usd"] = round(S["used_usd"] + 0.0093, 4)
                    if (turn + 1) % 3 == 0:
                        pid = random.choice(HOSTED)
                        S["deep_thinking"][str(pid)] = {"turn": turn + 1, "since_ms": int(time.time() * 1000)}
                else:
                    pid = random.choice(todo)
                    w = pending.get((turn, pid), 0) + 1
                    pending[(turn, pid)] = w
                    add_event(turn, pid, w, end=(w >= 2))
                bump()


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, obj, code=200):
        b = json.dumps(obj, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        path = self.path.split("?")[0]
        if path.startswith("/mock/"):
            with LOCK:
                set_mode(path[6:])
            self.send_response(302)
            self.send_header("Location", "/")
            self.end_headers()
            return
        if path in ("/", "/index.html"):
            nonce = secrets.token_urlsafe(12)
            html = HTML.read_text(encoding="utf-8").replace("__CSP_NONCE__", nonce).replace("__LOCAL_CSRF__", "x")
            b = html.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Security-Policy",
                             f"default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
            return
        if path == "/api/state":
            with LOCK:
                self._json({k: v for k, v in S.items() if not k.startswith("_")})
            return
        self._json({"ok": False}, 404)

    def do_POST(self):
        path = self.path.split("?")[0]
        n = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(n) or b"{}")
        with LOCK:
            if path == "/api/settings":
                S["token_configured"] = True
                S["account"] = {"label": "内测 alan", "remaining_usd": 18.42}
                S["map_mode"] = body.get("map_mode", "fog")
            elif path == "/api/game/launch":
                S["game"]["status"] = "launching"
                threading.Timer(3, lambda: (LOCK.acquire(), S["game"].update(status="menu"), bump(), LOCK.release())).start()
                threading.Timer(6, lambda: (LOCK.acquire(), ingame(), bump(), LOCK.release())).start()
            elif path == "/api/session/start":
                live(48)
                S["events"], S["plans"] = [], []
                S["s1_stats"] = {"waves": 0, "actions": 0, "total_latency_ms": 0, "categories": {}}
                S["used_usd"] = 0.0
                S["deep_thinking"] = {}
            elif path == "/api/session/stop":
                S["running"] = False
                S["status_zh"] = "已停止托管（已交回原版 AI）"
            elif path == "/api/app/diagnostics":
                self._json({"ok": True, "report": "mock diagnostics"})
                return
            elif path == "/api/app/upload-crash":
                self._json({"ok": True, "report_code": "K7Q2"})
                return
            elif path == "/api/update/check":
                self._json({"ok": True, "update": S["update"]})
                return
            bump()
        self._json({"ok": True})


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=8791)
    ap.add_argument("--mode", default="live")
    a = ap.parse_args()
    set_mode(a.mode)
    threading.Thread(target=ticker, daemon=True).start()
    print(f"preview: http://127.0.0.1:{a.port}/  (scenarios: /mock/fresh|menu|notuner|picker|live|live8|reconnect|finished|update)")
    ThreadingHTTPServer(("127.0.0.1", a.port), H).serve_forever()
