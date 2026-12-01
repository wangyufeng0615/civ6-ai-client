"""Minimal fail-closed FireTuner TCP transport (127.0.0.2:4318).

Protocol reference: lmwilki/civ6-mcp (MIT). No automatic command retry on uncertain outcomes.
"""
from __future__ import annotations

import re
import select
import socket
import struct
import time
import uuid


TUNER_HOST = "127.0.0.2"
TUNER_PORT = 4318


def parse_states(raw: str) -> dict[int, str]:
    parts = [x.strip() for x in re.split("[\x00\n]", raw) if x.strip()]
    return {int(parts[i]): parts[i + 1] for i in range(len(parts) - 1) if parts[i].isdigit()}


class Tuner:
    """Single-connection FireTuner client using 127.0.0.2:4318."""

    def __init__(self, host: str = TUNER_HOST, port: int = TUNER_PORT):
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.buffer = bytearray()
        try:
            self.socket.settimeout(8)
            self.socket.connect((host, port))
            self.drain(timeout=0.02)
            self.send(4, "APP:")
            self.identity = self.recv()[1]
            self.states: dict[int, str] = {}
            for _ in range(4):
                self.send(4, "LSQ:")
                self.states = parse_states(self.recv()[1])
                if self.states:
                    break
                time.sleep(0.25)
                self.drain()
        except BaseException:
            self.abort()
            raise

    def close(self) -> None:
        self.socket.close()

    def abort(self) -> None:
        try:
            try:
                self.socket.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        finally:
            self.socket.close()
        time.sleep(0.2)

    def __enter__(self) -> "Tuner":
        return self

    def __exit__(self, exc_type, *_) -> None:
        if exc_type is not None:
            self.abort()
        else:
            self.close()

    def send(self, tag: int, text: str) -> None:
        data = text.encode("utf-8") + b"\0"
        self.socket.sendall(struct.pack("<Ii", len(data), tag) + data)

    def recv(self, timeout: float = 8.0) -> tuple[int, str]:
        deadline = time.monotonic() + timeout
        while True:
            if len(self.buffer) >= 8:
                length, tag = struct.unpack("<Ii", self.buffer[:8])
                if not 0 < length <= 16 * 1024 * 1024:
                    raise RuntimeError(f"Invalid FireTuner frame length {length}")
                if len(self.buffer) >= length + 8:
                    data = bytes(self.buffer[8 : 8 + length])
                    del self.buffer[: 8 + length]
                    raw = data.rstrip(b"\0")
                    try:
                        payload = raw.decode("utf-8")
                    except UnicodeDecodeError:
                        payload = raw.decode("gb18030")
                    return tag, payload
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("FireTuner response timed out")
            self.socket.settimeout(remaining)
            chunk = self.socket.recv(65536)
            if not chunk:
                raise ConnectionError("FireTuner closed the socket")
            self.buffer.extend(chunk)

    def drain(self, timeout: float = 0.0) -> None:
        wait = timeout
        while True:
            if len(self.buffer) >= 8:
                try:
                    self.recv(timeout=0.01)
                    continue
                except (TimeoutError, socket.timeout):
                    return
            try:
                ready, _, _ = select.select([self.socket], [], [], wait)
            except (OSError, ValueError, TypeError):
                try:
                    self.recv(timeout=wait if wait > 0 else 0.01)
                    wait = 0.0
                    continue
                except (TimeoutError, socket.timeout):
                    return
            if not ready:
                return
            try:
                self.recv(timeout=0.02)
            except (TimeoutError, socket.timeout):
                return
            wait = 0.0

    def execute(self, code: str, context: str = "GameCore_Tuner", timeout: float = 15.0) -> list[str]:
        matches = [i for i, name in self.states.items() if name == context]
        if len(matches) != 1:
            raise RuntimeError(f"Expected one {context} context, found {matches}; states={self.states}")
        self.drain(timeout=0.0)
        sentinel = "CIVAI_DONE_" + uuid.uuid4().hex
        wrapped = (
            "local ok,err=pcall(function()\n"
            + code
            + '\nend); if not ok then print("CIVAI_ERROR|"..tostring(err)) end; print("'
            + sentinel
            + '")'
        )
        self.send(3, f"CMD:{matches[0]}:{wrapped}")
        output: list[str] = []
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Lua command completion unknown; NOT retried")
            _, payload = self.recv(remaining)
            if payload.startswith("ERR:"):
                raise RuntimeError(payload)
            if not payload.startswith("O"):
                continue
            text = payload.split(": ", 1)[1] if ": " in payload[2:] else payload.lstrip("O\x00")
            if text.strip() == sentinel:
                break
            output.append(text)
        errors = [s for s in output if s.startswith("CIVAI_ERROR|")]
        if errors:
            raise RuntimeError("\n".join(errors))
        return output
