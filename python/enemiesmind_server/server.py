"""Unified Local HTTP/1.1 Keep-Alive Inference Server for EnemiesMind v0.1.0.

Listens on `127.0.0.1:9110` and serves:
  - `GET /health`  -> `{"ok": true, "version": "v0.1.0", "device": "...", "lookahead_ready": true}`
  - `POST /decide` -> `{"chosen_idx": int, "move_id": str, "used_lookahead": bool, "latency_ms": float, "probs": [...]}`

Supports both Raw Neural (`28.40%` WR) and Stage 2C Prior-Regularized 1-Ply Lookahead
(`tau=0.40, K=4, Boss+Elite`, `26.00%` WR) with zero-cheat FairIntelMemory.
"""

from __future__ import annotations

import argparse
import json
import logging
import pathlib
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

# Ensure sibling modules resolve cleanly regardless of cwd
SERVER_DIR = pathlib.Path(__file__).resolve().parent
if str(SERVER_DIR) not in sys.path:
    sys.path.insert(0, str(SERVER_DIR))

from id_normalizer import IdNormalizer, get_normalizer
from lookahead_engine import LiveLookaheadEngine
from raw_policy import RawPolicyEngine

VERSION = "v0.1.0"
DEFAULT_HOST = "127.0.0.1"
DEFAULT_PORT = 9110

LOG = logging.getLogger("enemiesmind.server")


class EnemiesMindRuntime:
    """Shared GPU inference runtime guarded by a lock for deterministic CUDA execution."""

    def __init__(self, device: str | None = None) -> None:
        t0 = time.perf_counter()
        self.normalizer: IdNormalizer = get_normalizer()
        self.raw_engine = RawPolicyEngine(device=device)
        self.lookahead_engine = LiveLookaheadEngine(
            self.raw_engine,
            normalizer=self.normalizer,
        )
        self._gpu_lock = threading.Lock()
        self.raw_engine.warmup()
        elapsed = (time.perf_counter() - t0) * 1000.0
        LOG.info(
            "EnemiesMind %s loaded on %s (lookahead_ready=%s) in %.0f ms",
            VERSION,
            self.raw_engine.device_label,
            self.lookahead_engine.ready,
            elapsed,
        )

    def health(self) -> dict[str, Any]:
        return {
            "ok": True,
            "version": VERSION,
            "device": self.raw_engine.device_label,
            "lookahead_ready": bool(self.lookahead_engine.ready),
        }

    def decide(self, payload: dict[str, Any]) -> dict[str, Any]:
        t0 = time.perf_counter()
        enemy_row = self.normalizer.normalize_decide_request(payload)
        with self._gpu_lock:
            res = self.lookahead_engine.decide(payload, enemy_row)
        latency_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        return {
            "chosen_idx": int(res.chosen_idx),
            "move_id": str(res.move_id),
            "used_lookahead": bool(res.used_lookahead),
            "latency_ms": latency_ms,
            "probs": [round(float(p), 6) for p in res.probs],
        }


class EnemiesMindHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], runtime: EnemiesMindRuntime) -> None:
        self.runtime = runtime
        super().__init__(server_address, EnemiesMindHandler)


class EnemiesMindHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server: EnemiesMindHTTPServer  # type: ignore[assignment]

    def log_message(self, format: str, *args: Any) -> None:
        LOG.debug("HTTP %s - " + format, self.address_string(), *args)

    def _send_json(self, status_code: int, body: dict[str, Any]) -> None:
        raw = json.dumps(body, separators=(",", ":")).encode("utf-8")
        self.send_response(status_code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        if self.path.split("?", 1)[0] == "/health":
            self._send_json(200, self.server.runtime.health())
            return
        self._send_json(404, {"ok": False, "error": "not_found"})

    def do_POST(self) -> None:
        if self.path.split("?", 1)[0] != "/decide":
            self._send_json(404, {"ok": False, "error": "not_found"})
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
            raw_body = self.rfile.read(length) if length > 0 else b"{}"
            payload = json.loads(raw_body.decode("utf-8"))
            if not isinstance(payload, dict):
                self._send_json(400, {"ok": False, "error": "json_body_must_be_object"})
                return
            reply = self.server.runtime.decide(payload)
            self._send_json(200, reply)
        except Exception as exc:
            LOG.exception("Error handling /decide")
            self._send_json(500, {"ok": False, "error": str(exc)})


def create_server(
    host: str = DEFAULT_HOST,
    port: int = DEFAULT_PORT,
    device: str | None = None,
) -> EnemiesMindHTTPServer:
    runtime = EnemiesMindRuntime(device=device)
    return EnemiesMindHTTPServer((host, port), runtime)


def main() -> None:
    parser = argparse.ArgumentParser(description="EnemiesMind v0.1.0 Local Inference Server")
    parser.add_argument("--host", default=DEFAULT_HOST)
    parser.add_argument("--port", type=int, default=DEFAULT_PORT)
    parser.add_argument("--device", default=None, help="cuda:0 or cpu (default: auto)")
    parser.add_argument("--verbose", action="store_true")
    args = parser.parse_args()

    logging.basicConfig(
        level=logging.DEBUG if args.verbose else logging.INFO,
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
    )

    httpd = create_server(host=args.host, port=args.port, device=args.device)
    LOG.info("Listening on http://%s:%d (HTTP/1.1 keep-alive)", args.host, args.port)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        LOG.info("Shutting down EnemiesMind server...")
    finally:
        httpd.server_close()


if __name__ == "__main__":
    main()
