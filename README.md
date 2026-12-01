# Civ 6 Cloud AI Companion — MIT Auditable Thin Client

> Audit what runs on your PC: this local thin client **only** attaches Frida to verified single-player Civilization VI DX11 (`Steam 26595377`) and exposes a strict fail-closed RPC whitelist + local Chinese spectator UI (`http://127.0.0.1:8765`). All LLM prompts, compression codecs, multi-wave menus, and strategic planning live exclusively on the remote Cloud Brain server.

## Security & Control Boundaries

- **Transparent local plumbing (`rpc_guard.py`)**: Every remote RPC method and sub-operation is strictly allowlisted — the server **cannot** execute arbitrary Lua/JS (`eval`/`exec` blocked), **cannot** attach to multiplayer games, **cannot** control the detected local human player (`human_player_id`), and **cannot** overwrite unmarked saves.
- **Fail-closed binary verification (`civ6_locator.py`, `native_hooks.py`)**: Dynamically locates Steam Civ 6 DX11 from Windows Registry / `libraryfolders.vdf` (or `CIV6_EXE`) and verifies SHA-256 + pinned code bytes before loading any Frida interceptor.
- **No bundled game text**: Localized Chinese strings for the localhost spectator UI are extracted directly from the player's own local Steam Civilization VI installation at startup.
- **Instant vanilla restore**: Pressing `Ctrl+C` or dropping the WebSocket immediately disarms Frida hooks and restores vanilla AI cleanly without crashing your game.

## Quickstart

```powershell
pip install -r requirements.txt

# 1. Rival Mode with Managed Invite Token (zero LLM keys needed locally)
python -B -m civ6_ai_client.cli --server ws://127.0.0.1:8787/v1/session --token YOUR_INVITE_TOKEN --players rival

# 2. Stateless BYOK Mode (API key sent in WS headers and held only in Cloud Brain RAM)
python -B -m civ6_ai_client.cli --server wss://your-brain.example/v1/session --byok-gemini-key YOUR_KEY --players rival:2 --budget-usd 5.0
```

Open `http://127.0.0.1:8765` while playing to watch external AI civilizations' decisions, diplomatic deals, and 5-victory countdowns live in Chinese.

## Tests

```powershell
node --check civ6_ai_client\hooks\native_control.js
python -B -m unittest discover -s tests -v
```
