#!/usr/bin/env bash
# benches/stage6.sh — benchmark etapu 6 (auto-mirror + 1 strumień + kompresja + delta).
#
# (a) 1 serwer BEZ throttla: curl (1 poł.) vs xget — sufit = łącze/loopback,
#     1 źródło nie da się zrównoleglić ponad to.
# (b) 2 mirrory throttlowane (per-connection): xget vs xget --mirror x2
#     vs auto-mirror (bez flagi — wykrywa sąsiedni port) vs --no-auto-mirror.
# (c) fallback jednowątkowy na tekście: serwer bez Range (identity) oraz
#     serwer z gzip — xget dekompresuje na bieżąco, sha256 po dekompresji OK.
# (d) delta: re-add kompletnego pliku => instant skip.
#
# Zmienne: PORT (domyślnie 8961), RATE_MIB (domyślnie 4), FILE_MB (domyślnie 32).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
PORT="${PORT:-8961}"
PORT2="$((PORT + 1))"
RATE_MIB="${RATE_MIB:-4}"
FILE_MB="${FILE_MB:-32}"
URL="http://127.0.0.1:${PORT}/big${FILE_MB}m.bin"
URL2="http://127.0.0.1:${PORT2}/big${FILE_MB}m.bin"

XGET_BIN="$ROOT/target/release/xget"

echo "== budowanie xget (release) =="
cargo build --release --manifest-path "$ROOT/Cargo.toml"

command -v curl >/dev/null || { echo "brak curl w PATH"; exit 1; }

TMP="$(mktemp -d)"
SRV="$TMP/srv"
mkdir -p "$SRV"
trap 'kill "${SERVER_PID:-}" "${SERVER2_PID:-}" "${FAST_PID:-}" "${NORANGE_PID:-}" "${GZIP_PID:-}" 2>/dev/null || true; rm -rf "$TMP"' EXIT

echo "== plik testowy ${FILE_MB} MiB (losowy, niekompresowalny) =="
dd if=/dev/urandom of="$SRV/big${FILE_MB}m.bin" bs=1M count="$FILE_MB" status=none
EXPECTED_SHA="$(sha256sum "$SRV/big${FILE_MB}m.bin" | cut -d' ' -f1)"

echo "== plik tekstowy 8 MiB (wysoce kompresowalny) =="
TEXT_MB=8
for i in $(seq 1 $((TEXT_MB * 32))); do
  echo "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Wiersz $i — powtarzalny tekst do testu kompresji transferu. "
done > "$SRV/text.txt"
truncate -s "${TEXT_MB}M" "$SRV/text.txt" 2>/dev/null || true
TEXT_SHA="$(sha256sum "$SRV/text.txt" | cut -d' ' -f1)"
TEXT_URL="http://127.0.0.1:${PORT}/text.txt"

export XGET_CONFIG="$TMP/config.json"
export XGET_STATE="$TMP/state.json"

now() { date +%s.%N; }
speed() { # $1 = sekundy, $2 = MB -> MiB/s
  awk -v s="$1" -v m="$2" 'BEGIN { printf "%.2f", m / s }'
}
check() { # $1 = plik, $2 = oczekiwany sha -> OK/FAIL
  got="$(sha256sum "$1" | cut -d' ' -f1)"
  if [ "$got" = "$2" ]; then echo "sha256 OK"; else echo "sha256 FAIL"; fi
}

declare -a NAMES=() TIMES=() SPEEDS=() CHECKS=()
run_case() { # nazwa, plik_wynikowy, rozmiar_MB, oczekiwany_sha, reszta komendy...
  local name="$1"; shift
  local out="$1"; shift
  local mb="$1"; shift
  local sha="$1"; shift
  echo "== $name =="
  t0=$(now)
  # shellcheck disable=SC2068
  "$@" >/dev/null 2>"$out.log" || { echo "$name: BŁĄD"; tail -20 "$out.log"; exit 1; }
  t1=$(now)
  T=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')
  S=$(speed "$T" "$mb")
  C=$(check "$out" "$sha")
  echo "   czas: ${T} s, prędkość: ${S} MiB/s, ${C}"
  NAMES+=("$name"); TIMES+=("$T"); SPEEDS+=("$S"); CHECKS+=("$C")
}

# ---------- (b) serwery throttlowane: dwa identyczne mirrory ----------
echo "== start serwerów throttlowanych (${RATE_MIB} MiB/s na połączenie, porty $PORT/$PORT2) =="
python3 "$HERE/throttle_server.py" --docroot "$SRV" --port "$PORT" \
  --rate-mib "$RATE_MIB" >/dev/null 2>&1 &
SERVER_PID=$!
python3 "$HERE/throttle_server.py" --docroot "$SRV" --port "$PORT2" \
  --rate-mib "$RATE_MIB" >/dev/null 2>&1 &
SERVER2_PID=$!

for i in $(seq 1 50); do
  if curl -sf -o /dev/null -I "$URL" 2>/dev/null && curl -sf -o /dev/null -I "$URL2" 2>/dev/null; then break; fi
  sleep 0.2
  if [ "$i" = 50 ]; then echo "serwer nie wstał"; exit 1; fi
done

echo ""
echo "#### (a) 1 serwer bez throttla — tu sufit to loopback, nie liczba połączeń ####"
FAST_PORT="$((PORT + 20))"
FAST_URL="http://127.0.0.1:${FAST_PORT}/big${FILE_MB}m.bin"
python3 "$HERE/throttle_server.py" --docroot "$SRV" --port "$FAST_PORT" \
  --rate-mib 1000 >/dev/null 2>&1 &
FAST_PID=$!
for i in $(seq 1 50); do
  if curl -sf -o /dev/null -I "$FAST_URL" 2>/dev/null; then break; fi
  sleep 0.2
  if [ "$i" = 50 ]; then echo "szybki serwer nie wstał"; exit 1; fi
done
run_case "(a) curl 1 poł. (bez throttla)" "$TMP/a_curl.bin" "$FILE_MB" "$EXPECTED_SHA" \
  curl -s -o "$TMP/a_curl.bin" "$FAST_URL"
run_case "(a) xget (bez throttla)"        "$TMP/a_xget.bin" "$FILE_MB" "$EXPECTED_SHA" \
  "$XGET_BIN" add -o "$TMP/a_xget.bin" "$FAST_URL"

echo ""
echo "#### (b) 2 throttlowane mirrory ####"
run_case "(b) xget 1 źródło (--no-auto-mirror)" "$TMP/b1.bin" "$FILE_MB" "$EXPECTED_SHA" \
  "$XGET_BIN" add --no-auto-mirror -o "$TMP/b1.bin" "$URL"
run_case "(b) xget --mirror x2 (jawny)"        "$TMP/b2.bin" "$FILE_MB" "$EXPECTED_SHA" \
  "$XGET_BIN" add --mirror "$URL2" -o "$TMP/b2.bin" "$URL"
# auto-mirror: BEZ --mirror — sąsiedni port wykrywa heurystyka loopback
run_case "(b) xget auto-mirror (sam)"          "$TMP/b3.bin" "$FILE_MB" "$EXPECTED_SHA" \
  "$XGET_BIN" add -o "$TMP/b3.bin" "$URL"

# ---------- (c) fallback jednowątkowy: serwer bez Range + serwer z gzip ----------
echo ""
echo "#### (c) fallback jednowątkowy (serwer bez Range), tekst ${TEXT_MB} MiB ####"
cat > "$TMP/norange.py" <<'PY'
import os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
DOCROOT = sys.argv[1]
PORT = int(sys.argv[2])
class H(BaseHTTPRequestHandler):
    server_version = "NoRangeBench/1.0"
    protocol_version = "HTTP/1.1"
    def log_message(self, *args): pass
    def do_HEAD(self):
        p = os.path.join(DOCROOT, "text.txt")
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(os.path.getsize(p)))
        self.end_headers()
    def do_GET(self):
        p = os.path.join(DOCROOT, "text.txt")
        n = os.path.getsize(p)
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(n))
        self.end_headers()
        with open(p, "rb") as f:
            while True:
                d = f.read(65536)
                if not d: break
                try: self.wfile.write(d)
                except (BrokenPipeError, ConnectionResetError): break
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
PY
cat > "$TMP/gzip_server.py" <<'PY'
import gzip, os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
DOCROOT = sys.argv[1]
PORT = int(sys.argv[2])
RAW = open(os.path.join(DOCROOT, "text.txt"), "rb").read()
GZ = gzip.compress(RAW, compresslevel=6)
class H(BaseHTTPRequestHandler):
    server_version = "GzipBench/1.0"
    protocol_version = "HTTP/1.1"
    def log_message(self, *args): pass
    def _serve(self, body, enc):
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        if enc: self.send_header("Content-Encoding", enc)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command == "GET":
            try: self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError): pass
    def do_HEAD(self):
        self._serve(b"", None)
    def do_GET(self):
        ae = self.headers.get("Accept-Encoding", "")
        if "gzip" in ae:
            self._serve(GZ, "gzip")
        else:
            self._serve(RAW, None)
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
PY
NORANGE_PORT="$((PORT + 10))"
GZIP_PORT="$((PORT + 11))"
python3 "$TMP/norange.py" "$SRV" "$NORANGE_PORT" >/dev/null 2>&1 &
NORANGE_PID=$!
python3 "$TMP/gzip_server.py" "$SRV" "$GZIP_PORT" >/dev/null 2>&1 &
GZIP_PID=$!
sleep 1
for i in $(seq 1 30); do
  if curl -sf -o /dev/null "http://127.0.0.1:${NORANGE_PORT}/text.txt" 2>/dev/null \
  && curl -sf -o /dev/null "http://127.0.0.1:${GZIP_PORT}/text.txt" 2>/dev/null; then break; fi
  sleep 0.2
done

run_case "(c) xget -c1 bez Range (identity)" "$TMP/c1.bin" "$TEXT_MB" "$TEXT_SHA" \
  "$XGET_BIN" add -c 1 -o "$TMP/c1.bin" "http://127.0.0.1:${NORANGE_PORT}/text.txt"
run_case "(c) xget -c1 z gzip (dekompresja)" "$TMP/c2.bin" "$TEXT_MB" "$TEXT_SHA" \
  "$XGET_BIN" add -c 1 -o "$TMP/c2.bin" "http://127.0.0.1:${GZIP_PORT}/text.txt"
# kontrola: curl z --compressed też dekompresuje; bez flagi zapisuje gzip
curl -s --compressed -o "$TMP/c_curl.bin" "http://127.0.0.1:${GZIP_PORT}/text.txt"
CCheck=$(check "$TMP/c_curl.bin" "$TEXT_SHA")
echo "   (kontrola) curl --compressed: ${CCheck}"

wire_bytes() { # $1 = port -> liczba bajtów na drucie dla klienta gzip vs identity
  iden=$(curl -s -o /dev/null -w '%{size_download}' "http://127.0.0.1:$1/text.txt")
  gz=$(curl -s --compressed -o /dev/null -w '%{size_download}' "http://127.0.0.1:$1/text.txt")
  echo "$iden $gz"
}
echo "   bajty na drucie (identity vs gzip): $(wire_bytes "$GZIP_PORT")"

echo ""
echo "#### (d) delta: re-add kompletnego pliku => instant skip ####"
t0=$(now)
"$XGET_BIN" add -o "$TMP/a_xget.bin" "$URL" >/dev/null 2>"$TMP/delta.log" || { echo "delta: BŁĄD"; tail -20 "$TMP/delta.log"; exit 1; }
t1=$(now)
TDELTA=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')
echo "   re-add gotowego pliku: ${TDELTA} s (oczekiwane < 1 s, bez pobierania)"

echo ""
echo "================ wyniki stage6 (plik ${FILE_MB} MiB, throttle ${RATE_MIB} MiB/s/połączenie) ================"
printf "%-38s %10s %16s  %s\n" "tryb" "czas" "prędkość" "integralność"
for i in "${!NAMES[@]}"; do
  printf "%-38s %10s %16s  %s\n" "${NAMES[$i]}" "${TIMES[$i]} s" "${SPEEDS[$i]} MiB/s" "${CHECKS[$i]}"
done
echo "--------------------------------------------------------------------------------"
echo "delta re-add: ${TDELTA} s"
