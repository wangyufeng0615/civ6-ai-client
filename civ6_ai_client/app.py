"""Desktop browser-console entrypoint for h2o的文明6外接AI（客户端）."""
from __future__ import annotations

import argparse
import ctypes
import json
import os
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import webbrowser
from typing import Any

from civ6_ai_client import APP_NAME_ZH, __version__, civ6_locator
from civ6_ai_client.local_queries import game_context
from civ6_ai_client.local_spectator import SpectatorState, start_spectator_server
from civ6_ai_client.native_hooks import CURRENT_STEAM_BUILD, register_runtime_profile_overrides
from civ6_ai_client.rpc_guard import ClientRPCHandler
from civ6_ai_client.settings import load_settings, save_settings, settings_dir
from civ6_ai_client.tuner import Tuner
from civ6_ai_client.updater import (
    apply_update_and_restart,
    check_for_update,
    fetch_json,
    normalize_http_base,
)
from civ6_ai_client.ws_transport import ServerFatalError, WebSocketClient, WebSocketError


_MAX_LOG_BYTES = 2 * 1024 * 1024
_KEEP_LOG_BYTES = 256 * 1024


def _setup_frozen_logging() -> None:
    if sys.stdout is None or sys.stderr is None:
        log_dir = settings_dir()
        log_dir.mkdir(parents=True, exist_ok=True)
        log_file = log_dir / "client.log"
        try:
            if log_file.is_file() and log_file.stat().st_size > _MAX_LOG_BYTES:
                tail = log_file.read_bytes()[-_KEEP_LOG_BYTES:]
                log_file.write_bytes(tail)
        except OSError:
            pass
        fh = log_file.open("a", encoding="utf-8", buffering=1)
        if sys.stdout is None:
            sys.stdout = fh
        if sys.stderr is None:
            sys.stderr = fh


def _acquire_single_instance_mutex(port: int) -> tuple[Any, bool]:
    """Return `(handle, already_running)` using a per-user Windows named mutex."""
    if os.name != "nt" or port <= 0:
        return None, False
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    name = f"Local\\H2OCiv6AIClient_Port_{int(port)}"
    handle = k32.CreateMutexW(None, False, name)
    err = ctypes.get_last_error()
    return handle, bool(handle and err == 183)


class DesktopController:
    """Thread-safe controller backing the localhost Chinese player console UI."""

    _LAUNCH_GRACE_SECONDS = 90.0
    _NEW_PID_GRACE_SECONDS = 45.0
    _LAUNCH_HANDOFF_SECONDS = 15.0

    def __init__(self, spectator: SpectatorState) -> None:
        self.spectator = spectator
        self.settings = load_settings()
        self.stop_event = threading.Event()
        self._lock = threading.Lock()
        self._probe_lock = threading.Lock()
        self._ws: WebSocketClient | None = None
        self._guard: ClientRPCHandler | None = None
        self._session_thread: threading.Thread | None = None
        self._starting: bool = False
        self._stop_requested: bool = False
        self._latest_manifest: dict[str, Any] | None = None
        self._launched_at: float | None = None
        self._seen_pids: dict[int, float] = {}
        self._tuner_ok_pids: set[int] = set()
        self.spectator.update_control(
            server_url=self.settings["server_url"],
            token_configured=bool(self.settings.get("token")),
            remember_token=bool(self.settings.get("remember_token", True)),
            map_mode=str(self.settings.get("map_mode") or "fog"),
        )

    def sync_server_state(self) -> dict[str, Any]:
        """Fetch /v1/bootstrap, /v1/me (when token set), and /v1/update/manifest.json."""
        base = normalize_http_base(self.settings["server_url"])
        boot = fetch_json(f"{base}/v1/bootstrap", timeout=8.0)
        cfg = boot.get("config") if isinstance(boot.get("config"), dict) else {}
        register_runtime_profile_overrides(cfg.get("native_profiles_override"))
        self.spectator.update_control(bootstrap=cfg)

        tok = str(self.settings.get("token") or "").strip()
        account: dict[str, Any] | None = None
        if tok:
            try:
                me = fetch_json(f"{base}/v1/me", headers={"Authorization": f"Bearer {tok}"}, timeout=8.0)
                account = me.get("account") if isinstance(me, dict) else None
            except urllib.error.HTTPError as exc:
                raw_err = exc.read(1024).decode("utf-8", errors="replace")
                exc.close()
                raise RuntimeError(f"邀请码验证失败 (HTTP {exc.code}): {raw_err}") from None
        self.spectator.update_control(account=account, token_configured=bool(tok))

        upd = check_for_update(
            base,
            current_version=__version__,
            min_client_version=cfg.get("min_client_version"),
            timeout=8.0,
        )
        self._latest_manifest = upd.get("manifest")
        self.spectator.update_control(
            update={k: v for k, v in upd.items() if k != "manifest"},
        )
        return {"bootstrap": cfg, "account": account, "update": {k: v for k, v in upd.items() if k != "manifest"}}

    def poll_game_once(self, *, allow_while_starting: bool = False) -> dict[str, Any]:
        """Probe local Steam Civ 6 DX11 + FireTuner status without modifying game state."""
        with self._probe_lock:
            with self._lock:
                if (not allow_while_starting and self._starting) or (
                    self._session_thread is not None and self._session_thread.is_alive()
                ):
                    return self.spectator.snapshot().get("game", {})
                launched_at = self._launched_at

            now = time.monotonic()
            pids = civ6_locator.find_civ6_pids()
            if not pids:
                if launched_at is not None and (now - launched_at) < self._LAUNCH_HANDOFF_SECONDS:
                    info = {"status": "launching", "turn": None, "game_id": None, "players": []}
                    self.spectator.update_control(game=info)
                    return info
                with self._lock:
                    self._launched_at = None
                    self._seen_pids.clear()
                    self._tuner_ok_pids.clear()
                info = {"status": "not_running", "turn": None, "game_id": None, "players": []}
                self.spectator.update_control(game=info)
                return info

            pid_set = set(pids)
            with self._lock:
                for pid in list(self._seen_pids):
                    if pid not in pid_set:
                        self._seen_pids.pop(pid, None)
                self._tuner_ok_pids.intersection_update(pid_set)
                for pid in pids:
                    self._seen_pids.setdefault(pid, now)
                earliest_seen = min(self._seen_pids[pid] for pid in pids)
                launched_at = self._launched_at

            try:
                with Tuner() as t:
                    with self._lock:
                        self._launched_at = None
                        self._tuner_ok_pids.update(pid_set)
                    states = set(t.states.values())
                    if "InGame" not in states or "GameCore_Tuner" not in states:
                        info = {"status": "menu", "turn": None, "game_id": None, "players": []}
                        self.spectator.update_control(game=info)
                        return info
                    ctx = game_context(t)
            except OSError:
                with self._lock:
                    had_tuner_ok = bool(self._tuner_ok_pids & pid_set)
                if had_tuner_ok:
                    info = {"status": "loading", "turn": None, "game_id": None, "players": []}
                elif (launched_at is not None and (now - launched_at) < self._LAUNCH_GRACE_SECONDS) or (
                    (now - earliest_seen) < self._NEW_PID_GRACE_SECONDS
                ):
                    info = {"status": "launching", "turn": None, "game_id": None, "players": []}
                else:
                    info = {"status": "running_no_tuner", "turn": None, "game_id": None, "players": []}
                self.spectator.update_control(game=info)
                return info
            except RuntimeError as exc:
                info = {"status": "menu", "turn": None, "game_id": None, "players": [], "detail": str(exc)}
                self.spectator.update_control(game=info)
                return info

            if ctx.get("is_multiplayer") is True:
                info = {"status": "multiplayer_blocked", "turn": ctx.get("turn"), "game_id": ctx.get("game_id"), "players": []}
                self.spectator.update_control(game=info)
                return info

            info = {
                "status": "ingame_ready",
                "turn": ctx.get("turn"),
                "game_id": ctx.get("game_id"),
                "players": list(ctx.get("players") or ()),
            }
            self.spectator.update_control(game=info)
            return info

    def start_game_loop_poller(self) -> None:
        def _loop() -> None:
            while not self.stop_event.is_set():
                try:
                    self.poll_game_once()
                except Exception as exc:
                    print(f"[game poll warn] {type(exc).__name__}: {exc}", file=sys.stderr, flush=True)
                self.stop_event.wait(2.5)

        threading.Thread(target=_loop, name="civ6-game-poll", daemon=True).start()

    def handle_action(self, path: str, payload: dict[str, Any]) -> dict[str, Any]:
        if path == "/api/settings":
            clear_token = bool(payload.get("clear_token"))
            raw_tok = payload.get("token")
            if clear_token:
                eff_token = ""
            elif raw_tok is not None and str(raw_tok).strip():
                eff_token = str(raw_tok).strip()
            else:
                eff_token = str(self.settings.get("token") or "").strip()
            new_cfg = {
                "server_url": normalize_http_base(str(payload.get("server_url") or self.settings["server_url"])),
                "token": eff_token,
                "remember_token": bool(payload.get("remember_token", self.settings.get("remember_token", True))),
                "map_mode": str(payload.get("map_mode") or self.settings.get("map_mode", "fog")),
            }
            if new_cfg["map_mode"] not in {"fog", "terrain", "live", "none"}:
                raise ValueError("Invalid map_mode")
            old = dict(self.settings)
            self.settings = new_cfg
            try:
                synced = self.sync_server_state()
            except Exception:
                self.settings = old
                raise
            save_settings(new_cfg)
            self.spectator.update_control(
                server_url=new_cfg["server_url"],
                token_configured=bool(new_cfg["token"]),
                remember_token=new_cfg["remember_token"],
                map_mode=new_cfg["map_mode"],
            )
            return {"ok": True, **synced}

        if path == "/api/game/launch":
            if civ6_locator.find_civ6_pids():
                raise RuntimeError("检测到《文明 6》已在运行；如果是从 Steam 直接点开的，请先关闭后再点击一键启动。")
            proc = civ6_locator.launch_civ6_dx11("127.0.0.2")
            now = time.monotonic()
            with self._lock:
                self._launched_at = now
                if proc.pid:
                    self._seen_pids[proc.pid] = now
            self.spectator.update_control(game={"status": "launching", "turn": None, "game_id": None, "players": []})
            return {"ok": True, "pid": proc.pid}

        if path == "/api/game/refresh":
            return {"ok": True, "game": self.poll_game_once()}

        if path == "/api/update/check":
            return {"ok": True, **self.sync_server_state()}

        if path == "/api/update/apply":
            if not self._latest_manifest:
                self.sync_server_state()
            if not self._latest_manifest:
                raise RuntimeError("当前已是最新版本，无可用更新包。")
            self.stop_session()
            apply_update_and_restart(self._latest_manifest, server_url=self.settings["server_url"], exit_now=False)
            self.stop_event.set()
            return {"ok": True}

        if path == "/api/portal/open":
            tok = str(self.settings.get("token") or "").strip()
            if not tok:
                raise RuntimeError("请先在上方填写并保存邀请码")
            base = normalize_http_base(self.settings["server_url"])
            req = urllib.request.Request(
                f"{base}/v1/player/ticket",
                data=b"{}",
                method="POST",
                headers={
                    "Authorization": f"Bearer {tok}",
                    "Content-Type": "application/json",
                },
            )
            try:
                with urllib.request.urlopen(req, timeout=8.0) as resp:
                    res = json.loads(resp.read(65536).decode("utf-8"))
            except urllib.error.HTTPError as exc:
                raw = exc.read(4096).decode("utf-8", errors="replace")
                msg = raw
                try:
                    msg = str(json.loads(raw).get("error") or raw)
                except Exception:
                    pass
                raise RuntimeError(f"换取战报中心免密登录票据失败（HTTP {exc.code}）：{msg}") from exc
            login_url = str(res.get("login_url") or "")
            if not login_url.startswith("/auth/ticket?t=") or any(ord(ch) < 32 or ch.isspace() for ch in login_url):
                raise RuntimeError("服务端未返回有效登录地址")
            full_url = f"{base}{login_url}"
            webbrowser.open(full_url)
            return {"ok": True, "url": full_url}

        if path == "/api/session/start":
            return self.start_session(payload)

        if path == "/api/session/stop":
            self.stop_session()
            return {"ok": True}

        if path == "/api/app/shutdown":
            self.stop_session()
            self.stop_event.set()
            return {"ok": True}

        raise ValueError(f"Unsupported endpoint: {path}")

    def start_session(self, payload: dict[str, Any]) -> dict[str, Any]:
        with self._lock:
            if self._starting or (self._session_thread is not None and self._session_thread.is_alive()):
                raise RuntimeError("当前已有托管会话正在运行")
            self._starting = True

        try:
            tok = str(self.settings.get("token") or "").strip()
            if not tok:
                raise RuntimeError("请先在上方填写并保存您的邀请码")

            synced = self.sync_server_state()
            upd = synced["update"]
            if upd.get("required"):
                raise RuntimeError(
                    f"服务端要求最低客户端版本 v{synced['bootstrap'].get('min_client_version')}，请先点击“立即更新”。"
                )

            players_val = payload.get("players")
            if isinstance(players_val, list):
                if not players_val:
                    raise ValueError("请至少勾选 1 个要托管的电脑文明")
                players_spec = ",".join(str(int(x)) for x in players_val)
            else:
                players_spec = str(players_val or "rival").strip()
                if not players_spec:
                    raise ValueError("请指定要托管的文明")

            game = self.poll_game_once(allow_while_starting=True)
            if game.get("status") != "ingame_ready":
                raise RuntimeError("请先进入单人游戏局内地图，再开始托管")

            cfg = synced["bootstrap"] or {}
            map_mode = str(
                payload.get("map_mode")
                or self.settings.get("map_mode")
                or cfg.get("default_map_mode")
                or "fog"
            ).strip()
            if map_mode not in {"fog", "terrain", "live", "none"}:
                raise ValueError(f"Invalid map_mode: {map_mode!r}")

            base_http = normalize_http_base(self.settings["server_url"])
            parsed = urllib.parse.urlsplit(base_http)
            ws_scheme = "wss" if parsed.scheme == "https" else "ws"
            q = {
                "players": players_spec,
                "map_mode": map_mode,
                "client_version": __version__,
            }
            ws_url = urllib.parse.urlunsplit((ws_scheme, parsed.netloc, "/v1/session", urllib.parse.urlencode(q), ""))
            headers = {"Authorization": f"Bearer {tok}"}

            self.spectator.reset_session_view("正在连接云端大脑...")
            self.spectator.update_control(
                running=True,
                selected_players=players_val if isinstance(players_val, list) else [players_spec],
            )
            guard = ClientRPCHandler(spectator=self.spectator, native_build=CURRENT_STEAM_BUILD, allow_test_human=False)

            def _runner() -> None:
                ws = None
                try:
                    ws = WebSocketClient(ws_url, headers=headers)
                    with self._lock:
                        if self._stop_requested:
                            return
                        self._ws = ws
                    self.spectator.push({"kind": "status", "status_zh": "已连云端大脑"})
                    ws.run_rpc_loop(guard.handle, on_event=self.spectator.push)
                except Exception as exc:
                    with self._lock:
                        user_stopped = self._stop_requested
                    if not user_stopped:
                        print(f"[ws session error] {type(exc).__name__}: {exc}", file=sys.stderr, flush=True)
                        self.spectator.push({"kind": "fatal_error", "error_type": type(exc).__name__, "message": str(exc)})
                finally:
                    if ws is not None:
                        ws.close()
                    guard.close()
                    with self._lock:
                        self._ws = None
                        self._guard = None
                    self.spectator.update_control(running=False)
                    try:
                        self.sync_server_state()
                    except Exception as exc:
                        print(f"[post-session sync warn] {type(exc).__name__}: {exc}", file=sys.stderr, flush=True)

            th = threading.Thread(target=_runner, name="civ6-ws-session", daemon=True)
            with self._lock:
                self._stop_requested = False
                self._guard = guard
                self._session_thread = th
            th.start()
            return {"ok": True}
        finally:
            with self._lock:
                self._starting = False

    def stop_session(self) -> None:
        with self._lock:
            self._stop_requested = True
            ws = self._ws
            guard = self._guard
            th = self._session_thread
            was_active = bool(ws is not None or guard is not None or (th is not None and th.is_alive()))
        if ws is not None:
            ws.close()
        if th is not None and th.is_alive():
            th.join(timeout=8.0)
        if guard is not None:
            guard.close()
        if was_active:
            self.spectator.update_control(running=False, status_zh="已停止托管（已交回原版 AI）")


def main(argv: list[str] | None = None) -> int:
    _setup_frozen_logging()
    ap = argparse.ArgumentParser(description=APP_NAME_ZH)
    ap.add_argument("--port", type=int, default=8765)
    ap.add_argument("--no-browser", action="store_true")
    args = ap.parse_args(argv)

    mutex_handle, already_running = _acquire_single_instance_mutex(args.port)
    if already_running:
        if not args.no_browser:
            try:
                webbrowser.open(f"http://127.0.0.1:{args.port}/")
            except Exception:
                pass
        return 0

    spectator = SpectatorState(async_zh_load=True)
    ctrl = DesktopController(spectator)
    httpd, _, _ = start_spectator_server("127.0.0.1", args.port, spectator, action_handler=ctrl.handle_action)
    actual_port = httpd.server_address[1]
    url = f"http://127.0.0.1:{actual_port}/"

    # Non-blocking initial server sync + live game poller
    threading.Thread(target=lambda: _safe_init_sync(ctrl), daemon=True).start()
    ctrl.start_game_loop_poller()

    if not args.no_browser:
        try:
            webbrowser.open(url)
        except Exception as exc:
            print(f"[看板警告] 自动打开浏览器失败 ({type(exc).__name__}): {exc}", file=sys.stderr, flush=True)
    print(f"[{APP_NAME_ZH}] 控制台已就绪：{url}", flush=True)

    try:
        while not ctrl.stop_event.wait(0.5):
            pass
    except KeyboardInterrupt:
        pass
    finally:
        ctrl.stop_session()
        httpd.shutdown()
        httpd.server_close()
        if mutex_handle and os.name == "nt":
            try:
                ctypes.windll.kernel32.CloseHandle(mutex_handle)
            except Exception:
                pass
    return 0


def _safe_init_sync(ctrl: DesktopController) -> None:
    try:
        ctrl.sync_server_state()
    except Exception as exc:
        ctrl.spectator.update_control(status_zh=f"连接云端失败：{exc}")


if __name__ == "__main__":
    raise SystemExit(main())
