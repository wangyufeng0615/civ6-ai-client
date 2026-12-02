"""CLI entrypoint for Civ 6 Cloud AI Companion — Auditable MIT Thin Client."""
from __future__ import annotations

import argparse
import os
import sys
import time
import urllib.parse
import webbrowser
from typing import Any

from civ6_ai_client import civ6_locator
from civ6_ai_client.local_queries import game_context
from civ6_ai_client.local_spectator import SpectatorState, start_spectator_server
from civ6_ai_client.native_hooks import CURRENT_STEAM_BUILD
from civ6_ai_client.rpc_guard import ClientRPCHandler
from civ6_ai_client.tuner import Tuner
from civ6_ai_client.ws_transport import ServerFatalError, WebSocketClient, WebSocketError


def _ensure_game_running(no_launch: bool) -> None:
    pids = civ6_locator.find_civ6_pids()
    if pids:
        for _ in range(4):
            try:
                with Tuner():
                    print("[游戏] 已检测到文明6 (DX11 + FireTuner 127.0.0.2:4318)。", flush=True)
                    return
            except OSError:
                time.sleep(0.5)
        raise RuntimeError("检测到文明6正在运行，但 127.0.0.2:4318 调试端口未响应，请关闭游戏后重试。")
    if no_launch:
        raise RuntimeError("未检测到正在运行的文明6，且已传入 --no-launch。")
    print("[游戏] 正在启动文明6 DX11（自动挂载 127.0.0.2）...", flush=True)
    civ6_locator.launch_civ6_dx11("127.0.0.2")
    for _ in range(120):
        time.sleep(1.5)
        try:
            with Tuner():
                print("[游戏] FireTuner 调试端口已就绪。", flush=True)
                return
        except OSError:
            pass
    raise TimeoutError("等待文明6调试端口就绪超时。")


def _wait_for_ingame() -> None:
    last_warn_at = 0.0
    while True:
        try:
            with Tuner() as t:
                if "InGame" in t.states.values() and "GameCore_Tuner" in t.states.values():
                    game_context(t)
                    return
        except (OSError, RuntimeError) as exc:
            now = time.monotonic()
            if isinstance(exc, RuntimeError) and now - last_warn_at >= 10.0:
                last_warn_at = now
                print(f"[等待进入对局] {exc}", file=sys.stderr, flush=True)
        time.sleep(1.5)


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(description="Civ 6 Cloud AI Companion (MIT Thin Client)")
    ap.add_argument("--server", required=True, help="Cloud Brain WebSocket URL (ws:// or wss://)")
    ap.add_argument("--token", default="", help="Managed quota invite token (or set CIV6_AI_TOKEN)")
    ap.add_argument("--byok-gemini-key", default="", help="Stateless BYOK Gemini key (RAM-only on server)")
    ap.add_argument("--byok-openai-key", default="", help="Stateless BYOK OpenAI key (RAM-only on server)")
    ap.add_argument("--byok-openrouter-key", default="", help="Stateless BYOK OpenRouter key (RAM-only on server)")
    ap.add_argument("--players", default="rival", help="Controlled AI selector: rival | rival:N | all | 1,2,3")
    ap.add_argument("--budget-usd", type=float, default=None, help="Optional per-session soft USD cap")
    ap.add_argument("--decision-provider", choices=("auto", "jev", "openrouter", "gemini", "openai"), default=None)
    ap.add_argument("--decision-model", default=None)
    ap.add_argument("--plan-provider", choices=("auto", "openrouter", "gemini", "openai"), default=None)
    ap.add_argument("--plan-model", default=None)
    ap.add_argument("--plan-effort", choices=("low", "medium", "high"), default="medium")
    ap.add_argument("--plan-every", type=int, default=12)
    ap.add_argument("--max-decisions-per-turn", type=int, default=30)
    ap.add_argument("--rounds", type=int, default=0, help="0 = run until victory/budget/Ctrl+C")
    ap.add_argument("--map-mode", choices=("live", "terrain", "none", "fog"), default="fog")
    ap.add_argument("--native-build", default=CURRENT_STEAM_BUILD)
    ap.add_argument("--spectator-port", type=int, default=8765)
    ap.add_argument("--no-browser", action="store_true")
    ap.add_argument("--no-launch", action="store_true")
    ap.add_argument("--game-id", default="", help="Optional explicit session CIVAI_TEST_ID marker")
    ap.add_argument("--allow-test-human-advance", action="store_true", help="Opt-in test harness only (CivAI_ saves)")
    return ap


def run_client(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    spectator_state = SpectatorState()
    httpd, _, _ = start_spectator_server("127.0.0.1", args.spectator_port, spectator_state)
    url = f"http://127.0.0.1:{args.spectator_port}/"
    print(f"[看板] 中文监控面板已就绪：{url}", flush=True)
    if not args.no_browser:
        try:
            webbrowser.open(url)
        except Exception as exc:
            print(f"[看板警告] 自动打开浏览器失败 ({type(exc).__name__}): {exc}", file=sys.stderr, flush=True)

    _ensure_game_running(args.no_launch)
    print("[游戏] 请在游戏内加载或开始单人存档，检测中...", flush=True)
    _wait_for_ingame()

    token = args.token or os.environ.get("CIV6_AI_TOKEN", "")
    byok_gem = args.byok_gemini_key or os.environ.get("CIV6_BYOK_GEMINI_KEY", "")
    byok_oai = args.byok_openai_key or os.environ.get("CIV6_BYOK_OPENAI_KEY", "")
    byok_or = args.byok_openrouter_key or os.environ.get("CIV6_BYOK_OPENROUTER_KEY", "")

    headers: dict[str, str] = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if byok_gem:
        headers["X-BYOK-Gemini-Key"] = byok_gem
    if byok_oai:
        headers["X-BYOK-OpenAI-Key"] = byok_oai
    if byok_or:
        headers["X-BYOK-OpenRouter-Key"] = byok_or

    q = {
        "players": args.players,
        "plan_effort": args.plan_effort,
        "plan_every": str(args.plan_every),
        "max_decisions_per_turn": str(args.max_decisions_per_turn),
        "rounds": str(args.rounds),
        "map_mode": args.map_mode,
        "allow_test_human": "1" if args.allow_test_human_advance else "0",
    }
    if args.decision_provider:
        q["decision_provider"] = args.decision_provider
    if args.decision_model:
        q["decision_model"] = args.decision_model
    if args.plan_provider:
        q["plan_provider"] = args.plan_provider
    if args.plan_model:
        q["plan_model"] = args.plan_model
    if args.budget_usd is not None:
        q["budget_usd"] = str(args.budget_usd)
    if args.game_id:
        q["game_id"] = args.game_id

    parsed = urllib.parse.urlsplit(args.server)
    existing_q = urllib.parse.parse_qs(parsed.query)
    merged_q = {k: v[0] for k, v in existing_q.items() if v}
    merged_q.update(q)
    ws_url = urllib.parse.urlunsplit(
        (parsed.scheme, parsed.netloc, parsed.path or "/v1/session", urllib.parse.urlencode(merged_q), "")
    )

    guard = ClientRPCHandler(
        spectator=spectator_state,
        native_build=args.native_build,
        allow_test_human=args.allow_test_human_advance,
    )
    ws = None
    rc = 0
    try:
        print(f"[云端] 正在连接大脑服务 {parsed.scheme}://{parsed.netloc} ...", flush=True)
        ws = WebSocketClient(ws_url, headers=headers)
        spectator_state.push({"kind": "status", "status_zh": "已连云端大脑"})
        ws.run_rpc_loop(guard.handle, on_event=spectator_state.push)
    except (ServerFatalError, WebSocketError) as exc:
        spectator_state.push({"kind": "fatal_error", "error_type": type(exc).__name__, "message": str(exc)})
        print(f"\n[错误] 云端托管异常中止 ({type(exc).__name__}): {exc}", file=sys.stderr, flush=True)
        rc = 1
    except KeyboardInterrupt:
        print("\n[退出] 收到中断信号，正在安全释放原生 AI 控制权...", flush=True)
    finally:
        if ws is not None:
            ws.close()
        guard.close()
        httpd.shutdown()
        httpd.server_close()
    return rc


def main() -> None:
    raise SystemExit(run_client())


if __name__ == "__main__":
    main()
