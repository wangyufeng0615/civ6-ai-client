"""Pure-stdlib RFC 6455 WebSocket client (ws:// and wss://) for Reverse-RPC sessions.

Supports large JSON frames (>1 MB), fragmented frames, ping/pong keepalive, and custom
auth/BYOK headers kept strictly in memory and never logged to disk.
"""
from __future__ import annotations

import base64
import gzip
import hashlib
import json
import os
import socket
import ssl
import struct
import threading
import urllib.parse
import zlib
from typing import Any, Callable


_WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
WS_GZIP_THRESHOLD = 2048
MAX_WS_DECOMPRESSED_BYTES = 64 * 1024 * 1024
WS_COMPRESS_HEADER = "X-CivAI-WS-Compress"
OP_CONT = 0x0
OP_TEXT = 0x1
OP_BIN = 0x2
OP_CLOSE = 0x8
OP_PING = 0x9
OP_PONG = 0xA


class WebSocketError(RuntimeError):
    """Raised on WebSocket handshake or framing failures."""


class ServerFatalError(WebSocketError):
    """Raised when the Cloud Brain server reports a fatal session error or closes abnormally."""


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("WebSocket connection closed by peer")
        buf.extend(chunk)
    return bytes(buf)


def _xor_mask(payload: bytes, mask_key: bytes) -> bytes:
    n = len(payload)
    if not n:
        return b""
    rep = (mask_key * ((n + 3) // 4))[:n]
    return (int.from_bytes(payload, "little") ^ int.from_bytes(rep, "little")).to_bytes(n, "little")


def _decode_ws_payload(opcode: int, raw: bytes) -> str:
    if opcode == OP_BIN and len(raw) >= 2 and raw[0] == 0x1F and raw[1] == 0x8B:
        decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
        out = decomp.decompress(raw, MAX_WS_DECOMPRESSED_BYTES + 1)
        if len(out) > MAX_WS_DECOMPRESSED_BYTES or decomp.unconsumed_tail:
            raise WebSocketError(
                f"Oversized decompressed WebSocket message (>{MAX_WS_DECOMPRESSED_BYTES} bytes)"
            )
        tail = decomp.flush()
        if len(out) + len(tail) > MAX_WS_DECOMPRESSED_BYTES or not decomp.eof:
            raise WebSocketError(
                f"Oversized or truncated gzip WebSocket message (>{MAX_WS_DECOMPRESSED_BYTES} bytes)"
            )
        raw = out + tail
    return raw.decode("utf-8")


def encode_client_frame(opcode: int, payload: bytes) -> bytes:
    fin_op = 0x80 | (opcode & 0x0F)
    mask_key = os.urandom(4)
    length = len(payload)
    header = bytearray([fin_op])
    if length < 126:
        header.append(0x80 | length)
    elif length <= 0xFFFF:
        header.append(0x80 | 126)
        header.extend(struct.pack("!H", length))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack("!Q", length))
    header.extend(mask_key)
    masked = _xor_mask(payload, mask_key)
    return bytes(header) + masked


def read_server_frame(sock: socket.socket) -> tuple[int, bytes, bool]:
    first, second = _recv_exact(sock, 2)
    fin = bool(first & 0x80)
    opcode = first & 0x0F
    masked = bool(second & 0x80)
    length = second & 0x7F
    if length == 126:
        (length,) = struct.unpack("!H", _recv_exact(sock, 2))
    elif length == 127:
        (length,) = struct.unpack("!Q", _recv_exact(sock, 8))
    if length > 64 * 1024 * 1024:
        raise WebSocketError(f"Oversized WebSocket frame: {length}")
    mask_key = _recv_exact(sock, 4) if masked else b""
    payload = _recv_exact(sock, length) if length else b""
    if masked:
        payload = _xor_mask(payload, mask_key)
    return opcode, payload, fin


def _enable_tcp_keepalive(sock: socket.socket) -> None:
    try:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    except OSError:
        pass
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
    except OSError:
        return
    if os.name == "nt" and hasattr(socket, "SIO_KEEPALIVE_VALS"):
        try:
            sock.ioctl(socket.SIO_KEEPALIVE_VALS, (1, 30000, 5000))
        except OSError:
            pass
    else:
        for opt, val in (("TCP_KEEPIDLE", 30), ("TCP_KEEPINTVL", 10), ("TCP_KEEPCNT", 3)):
            if hasattr(socket, opt):
                try:
                    sock.setsockopt(socket.IPPROTO_TCP, getattr(socket, opt), val)
                except OSError:
                    pass


class WebSocketClient:
    """Thread-safe RFC 6455 client supporting ws:// and wss://."""

    def __init__(
        self,
        url: str,
        *,
        headers: dict[str, str] | None = None,
        timeout: float = 20.0,
        ssl_context: ssl.SSLContext | None = None,
    ):
        self.url = url
        self.headers = dict(headers or {})
        self.timeout = float(timeout)
        self.ssl_context = ssl_context
        self._sock: socket.socket | None = None
        self._send_lock = threading.Lock()
        self._closed = threading.Event()
        self.supports_gzip = False
        self._connect()

    def _connect(self) -> None:
        parsed = urllib.parse.urlsplit(self.url)
        scheme = parsed.scheme.lower()
        if scheme not in {"ws", "wss"}:
            raise ValueError(f"Unsupported WebSocket scheme: {parsed.scheme!r}")
        host = parsed.hostname
        if not host:
            raise ValueError(f"Invalid WebSocket URL: {self.url!r}")
        port = parsed.port or (443 if scheme == "wss" else 80)
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"

        raw = socket.create_connection((host, port), timeout=self.timeout)
        sock: socket.socket = raw
        try:
            _enable_tcp_keepalive(raw)
            if scheme == "wss":
                ctx = self.ssl_context or ssl.create_default_context()
                sock = ctx.wrap_socket(raw, server_hostname=host)
            sock.settimeout(self.timeout)

            key = base64.b64encode(os.urandom(16)).decode("ascii")
            expected_accept = base64.b64encode(
                hashlib.sha1((key + _WS_GUID).encode("ascii")).digest()
            ).decode("ascii")

            host_hdr = host if ((scheme == "ws" and port == 80) or (scheme == "wss" and port == 443)) else f"{host}:{port}"
            req_lines = [
                f"GET {path} HTTP/1.1",
                f"Host: {host_hdr}",
                "Upgrade: websocket",
                "Connection: Upgrade",
                f"Sec-WebSocket-Key: {key}",
                "Sec-WebSocket-Version: 13",
            ]
            has_compress_hdr = any(k.lower() == WS_COMPRESS_HEADER.lower() for k in self.headers)
            if not has_compress_hdr:
                req_lines.append(f"{WS_COMPRESS_HEADER}: gzip")
            for k, v in self.headers.items():
                if v is not None and str(v):
                    req_lines.append(f"{k}: {v}")
            req_lines.append("")
            req_lines.append("")
            sock.sendall("\r\n".join(req_lines).encode("utf-8"))

            buf = bytearray()
            while b"\r\n\r\n" not in buf:
                chunk = sock.recv(4096)
                if not chunk:
                    raise WebSocketError("Server closed connection during WebSocket handshake")
                buf.extend(chunk)
                if len(buf) > 65536:
                    raise WebSocketError("Oversized HTTP upgrade response")

            head_end = buf.index(b"\r\n\r\n")
            head_text = bytes(buf[:head_end]).decode("utf-8", errors="replace")
            extra = bytes(buf[head_end + 4 :])
            if extra:
                # Put unparsed WebSocket bytes back behind a simple buffered reader wrapper if needed.
                sock = _PrefixedSocket(sock, extra)

            lines = head_text.split("\r\n")
            status_line = lines[0] if lines else ""
            parts = status_line.split(" ", 2)
            if len(parts) < 2 or parts[1] != "101":
                raise WebSocketError(f"WebSocket upgrade rejected: {status_line}")

            resp_headers: dict[str, str] = {}
            for ln in lines[1:]:
                if ":" in ln:
                    hk, hv = ln.split(":", 1)
                    resp_headers[hk.strip().lower()] = hv.strip()
            if resp_headers.get("sec-websocket-accept") != expected_accept:
                raise WebSocketError("Invalid Sec-WebSocket-Accept header")
            self.supports_gzip = any(
                tok.strip().lower() == "gzip"
                for tok in resp_headers.get(WS_COMPRESS_HEADER.lower(), "").split(",")
                if tok.strip()
            )

            sock.settimeout(None)
            self._sock = sock
        except BaseException:
            try:
                sock.close()
            except OSError:
                pass
            raise

    def send_text(self, text: str) -> None:
        self._send_raw(OP_TEXT, text.encode("utf-8"))

    def send_json(self, obj: Any) -> None:
        raw = json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        if self.supports_gzip and len(raw) >= WS_GZIP_THRESHOLD:
            comp = gzip.compress(raw, compresslevel=1)
            if len(comp) < len(raw):
                self._send_raw(OP_BIN, comp)
                return
        self._send_raw(OP_TEXT, raw)

    def _send_raw(self, opcode: int, payload: bytes) -> None:
        sock = self._sock
        if sock is None or self._closed.is_set():
            raise WebSocketError("WebSocket is closed")
        frame = encode_client_frame(opcode, payload)
        with self._send_lock:
            sock.sendall(frame)

    def recv_message(self) -> str | None:
        sock = self._sock
        if sock is None or self._closed.is_set():
            return None
        chunks: list[bytes] = []
        expecting_cont = False
        first_opcode = OP_TEXT
        while True:
            opcode, payload, fin = read_server_frame(sock)
            if opcode == OP_PING:
                self._send_raw(OP_PONG, payload)
                continue
            if opcode == OP_PONG:
                continue
            if opcode == OP_CLOSE:
                close_code = struct.unpack("!H", payload[:2])[0] if len(payload) >= 2 else None
                try:
                    self._send_raw(OP_CLOSE, payload[:2])
                except OSError:
                    pass
                self.close()
                if close_code is not None and close_code not in (1000, 1001):
                    raise ServerFatalError(f"Server closed connection with error code {close_code}")
                return None
            if opcode in (OP_TEXT, OP_BIN):
                first_opcode = opcode
                chunks = [payload]
                expecting_cont = not fin
                if fin:
                    return _decode_ws_payload(first_opcode, payload)
            elif opcode == OP_CONT and expecting_cont:
                chunks.append(payload)
                if fin:
                    return _decode_ws_payload(first_opcode, b"".join(chunks))
            else:
                raise WebSocketError(f"Unexpected WebSocket opcode {opcode}")

    def run_rpc_loop(self, handler: Callable[[str, dict[str, Any]], Any], on_event: Callable[[dict[str, Any]], None] | None = None) -> None:
        """Serve synchronous Reverse-RPC calls from Cloud Brain until closed."""
        try:
            while not self._closed.is_set():
                try:
                    raw = self.recv_message()
                except (OSError, EOFError):
                    if self._closed.is_set():
                        break
                    raise
                if raw is None:
                    break
                msg = json.loads(raw)
                kind = msg.get("kind")
                if kind == "event":
                    if on_event is not None:
                        on_event(msg.get("payload") or {})
                    continue
                if kind == "fatal_error":
                    err = msg.get("error") or {}
                    etype = str(err.get("type") or "ServerError")
                    emsg = str(err.get("message") or "")
                    if on_event is not None:
                        on_event({"kind": "fatal_error", "error_type": etype, "message": emsg})
                    raise ServerFatalError(f"{etype}: {emsg}" if emsg else etype)
                if kind == "rpc_request":
                    req_id = msg.get("id")
                    method = msg.get("method", "")
                    params = msg.get("params") or {}
                    try:
                        result = handler(method, params)
                        self.send_json({"kind": "rpc_response", "id": req_id, "ok": True, "result": result})
                    except Exception as exc:
                        self.send_json(
                            {
                                "kind": "rpc_response",
                                "id": req_id,
                                "ok": False,
                                "error": {"type": type(exc).__name__, "message": str(exc)},
                            }
                        )
        finally:
            self.close()

    def close(self) -> None:
        if self._closed.is_set():
            return
        self._closed.set()
        sock = self._sock
        self._sock = None
        if sock is not None:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass


class _PrefixedSocket:
    """Thin socket adapter preserving trailing bytes read during HTTP upgrade."""

    def __init__(self, inner: socket.socket, initial: bytes):
        self._inner = inner
        self._buf = bytearray(initial)

    def recv(self, n: int) -> bytes:
        if self._buf:
            out = bytes(self._buf[:n])
            del self._buf[:n]
            return out
        return self._inner.recv(n)

    def sendall(self, data: bytes) -> None:
        self._inner.sendall(data)

    def settimeout(self, t: float | None) -> None:
        self._inner.settimeout(t)

    def shutdown(self, how: int) -> None:
        self._inner.shutdown(how)

    def close(self) -> None:
        self._inner.close()
