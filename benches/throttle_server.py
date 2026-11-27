#!/usr/bin/env python3
"""Lokalny serwer HTTP z limitem przepustowości NA POŁĄCZENIE.

Służy do benchmarku `benches/compare.sh`: każde połączenie (także każdy
segment Range) jest niezależnie throttlowane do `--rate-mib` MiB/s, więc
pobieranie wielosegmentowe skaluje się prawie liniowo z liczbą połączeń —
jak serwer z limitem per-connection (np. darmowy hosting z filmiku o Prism).

Użycie:
    python3 throttle_server.py --docroot DIR --port 8931 --rate-mib 10

Wymaga tylko standardowej biblioteki Pythona.
"""

import argparse
import os
import re
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DOCROOT = "."
RATE_BPS = 10 * 1024 * 1024  # per connection
# Duża porcja = mało sleepów na sekundę = mniejszy błąd systematyczny
# oversleep przy wielu konkurujących wątkach (GIL).
CHUNK = 256 * 1024

RANGE_RE = re.compile(r"bytes=(\d*)-(\d*)\s*$")


class Handler(BaseHTTPRequestHandler):
    server_version = "ThrottleBench/1.0"
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # wycisz logi — benchmark ma być czytelny
        pass

    def _resolve(self):
        raw = urllib.parse.unquote(urllib.parse.urlparse(self.path).path)
        rel = os.path.normpath(raw.lstrip("/"))
        if rel.startswith("..") or os.path.isabs(rel):
            return None
        full = os.path.join(DOCROOT, rel)
        if not os.path.isfile(full):
            return None
        return full

    def _send_headers(self, code, length, extra=None):
        self.send_response(code)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(length))
        self.send_header("Accept-Ranges", "bytes")
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()

    def do_HEAD(self):
        path = self._resolve()
        if path is None:
            self.send_error(404)
            return
        self._send_headers(200, os.path.getsize(path))

    def do_GET(self):
        path = self._resolve()
        if path is None:
            self.send_error(404)
            return
        size = os.path.getsize(path)
        start, end = 0, size - 1
        code, extra = 200, None

        rng = self.headers.get("Range")
        if rng is not None:
            m = RANGE_RE.match(rng)
            if not m:
                self.send_error(416)
                return
            first, last = m.group(1), m.group(2)
            if first == "" and last == "":
                self.send_error(416)
                return
            if first == "":
                # suffix: ostatnie N bajtów
                start, end = max(0, size - int(last)), size - 1
            elif last == "":
                start, end = int(first), size - 1
            else:
                start, end = int(first), int(last)
            if start >= size or end < start:
                self.send_error(416)
                return
            end = min(end, size - 1)
            code = 206
            extra = {"Content-Range": f"bytes {start}-{end}/{size}"}

        length = end - start + 1
        self._send_headers(code, length, extra)
        if self.command == "HEAD":
            return
        # Wysyłka z pacingiem: każde połączenie ma własny licznik,
        # więc limit jest per-connection, nie globalny.
        sent = 0
        t0 = time.monotonic()
        try:
            with open(path, "rb") as f:
                f.seek(start)
                remaining = length
                while remaining > 0:
                    data = f.read(min(CHUNK, remaining))
                    if not data:
                        break
                    self.wfile.write(data)
                    sent += len(data)
                    remaining -= len(data)
                    expected = sent / RATE_BPS
                    dt = time.monotonic() - t0
                    if expected > dt:
                        time.sleep(expected - dt)
        except (BrokenPipeError, ConnectionResetError):
            pass  # klient zamknął (np. restart segmentu) — normalne


def main():
    global DOCROOT, RATE_BPS, CHUNK
    ap = argparse.ArgumentParser(description="throttlowany serwer HTTP do benchmarku xget")
    ap.add_argument("--docroot", default=".", help="katalog z plikami do serwowania")
    ap.add_argument("--port", type=int, default=8931)
    ap.add_argument("--rate-mib", type=float, default=10.0,
                    help="limit MiB/s NA POŁĄCZENIE (float)")
    ap.add_argument("--chunk-kb", type=int, default=256, help="wielkość porcji wysyłki")
    args = ap.parse_args()
    DOCROOT = os.path.abspath(args.docroot)
    RATE_BPS = args.rate_mib * 1024 * 1024
    CHUNK = args.chunk_kb * 1024

    srv = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    srv.daemon_threads = True
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
