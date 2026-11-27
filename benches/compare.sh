#!/usr/bin/env bash
# benches/compare.sh — benchmark prędkości xget vs 1 połączenie (curl).
#
# Stawia lokalny serwer HTTP z limitem NA POŁĄCZENIE (throttle per-connection,
# jak darmowe hostingi z limitami), po czym pobiera ten sam plik 100 MiB
# trzema sposobami:
#   1. curl (1 połączenie),
#   2. `xget` z domyślną liczbą połączeń,
#   3. `xget -c 32`.
# Wypisuje czasy, prędkości, sumy kontrolne i zwycięzcę.
#
# Zmienne środowiskowe: PORT (domyślnie 8931), RATE_MIB (domyślnie 10).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
PORT="${PORT:-8931}"
RATE_MIB="${RATE_MIB:-10}"
FILE_MB=100
URL="http://127.0.0.1:${PORT}/big${FILE_MB}m.bin"

XGET_BIN="$ROOT/target/release/xget"

echo "== budowanie xget (release) =="
cargo build --release --manifest-path "$ROOT/Cargo.toml"

command -v curl >/dev/null || { echo "brak curl w PATH"; exit 1; }

TMP="$(mktemp -d)"
SRV="$TMP/srv"
mkdir -p "$SRV"
trap 'kill "${SERVER_PID:-}" 2>/dev/null || true; rm -rf "$TMP"' EXIT

echo "== plik testowy ${FILE_MB} MiB =="
dd if=/dev/zero of="$SRV/big${FILE_MB}m.bin" bs=1M count="$FILE_MB" status=none
EXPECTED_SHA="$(sha256sum "$SRV/big${FILE_MB}m.bin" | cut -d' ' -f1)"

echo "== start serwera (throttle ${RATE_MIB} MiB/s na połączenie, port $PORT) =="
python3 "$HERE/throttle_server.py" --docroot "$SRV" --port "$PORT" \
  --rate-mib "$RATE_MIB" >/dev/null 2>&1 &
SERVER_PID=$!

for i in $(seq 1 50); do
  if curl -sf -o /dev/null -I "$URL" 2>/dev/null; then break; fi
  sleep 0.2
  if [ "$i" = 50 ]; then echo "serwer nie wstał"; exit 1; fi
done

SIZE_BYTES=$((FILE_MB * 1024 * 1024))

now() { date +%s.%N; }
speed() { # $1 = sekundy -> MiB/s
  awk -v s="$1" -v m="$FILE_MB" 'BEGIN { printf "%.2f", m / s }'
}

check() { # $1 = plik -> OK/FAIL
  got="$(sha256sum "$1" | cut -d' ' -f1)"
  if [ "$got" = "$EXPECTED_SHA" ]; then echo "sha256 OK"; else echo "sha256 FAIL"; fi
}

export XGET_CONFIG="$TMP/config.json"
export XGET_STATE="$TMP/state.json"

echo "== 1/3: curl (1 połączenie) =="
t0=$(now)
curl -s -o "$TMP/curl.bin" "$URL"
t1=$(now)
T_CURL=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')
S_CURL=$(speed "$T_CURL")
C_CURL=$(check "$TMP/curl.bin")
echo "   czas: ${T_CURL} s, prędkość: ${S_CURL} MiB/s, ${C_CURL}"

echo "== 2/3: xget (domyślnie) =="
t0=$(now)
"$XGET_BIN" add -o "$TMP/xget_def.bin" "$URL" >/dev/null 2>"$TMP/xget_def.log" || {
  echo "xget domyślnie: BŁĄD"; tail -20 "$TMP/xget_def.log"; exit 1; }
t1=$(now)
T_DEF=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')
S_DEF=$(speed "$T_DEF")
C_DEF=$(check "$TMP/xget_def.bin")
echo "   czas: ${T_DEF} s, prędkość: ${S_DEF} MiB/s, ${C_DEF}"

echo "== 3/3: xget -c 32 =="
t0=$(now)
"$XGET_BIN" add -c 32 -o "$TMP/xget_32.bin" "$URL" >/dev/null 2>"$TMP/xget_32.log" || {
  echo "xget -c 32: BŁĄD"; tail -20 "$TMP/xget_32.log"; exit 1; }
t1=$(now)
T_MAX=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')
S_MAX=$(speed "$T_MAX")
C_MAX=$(check "$TMP/xget_32.bin")
echo "   czas: ${T_MAX} s, prędkość: ${S_MAX} MiB/s, ${C_MAX}"

WINNER="curl (1 połączenie)"
WIN_T="$T_CURL"
# shellcheck disable=SC2003
if awk "BEGIN { exit !($T_DEF < $WIN_T) }"; then WINNER="xget (domyślnie)"; WIN_T="$T_DEF"; fi
if awk "BEGIN { exit !($T_MAX < $WIN_T) }"; then WINNER="xget -c 32"; WIN_T="$T_MAX"; fi

UP_DEF=$(awk -v a="$S_DEF" -v b="$S_CURL" 'BEGIN { printf "%.1f", a / b }')
UP_MAX=$(awk -v a="$S_MAX" -v b="$S_CURL" 'BEGIN { printf "%.1f", a / b }')

echo ""
echo "================ wyniki (plik ${FILE_MB} MiB, throttle ${RATE_MIB} MiB/s/połączenie) ================"
printf "%-22s %10s %16s  %s\n" "sposób" "czas" "prędkość" "integralność"
printf "%-22s %10s %16s  %s\n" "curl (1 połączenie)" "${T_CURL} s" "${S_CURL} MiB/s" "$C_CURL"
printf "%-22s %10s %16s  %s\n" "xget (domyślnie)" "${T_DEF} s" "${S_DEF} MiB/s" "$C_DEF"
printf "%-22s %10s %16s  %s\n" "xget -c 32" "${T_MAX} s" "${S_MAX} MiB/s" "$C_MAX"
echo "--------------------------------------------------------------------------------"
echo "zwycięzca: $WINNER"
echo "przyspieszenie vs curl: xget domyślnie ${UP_DEF}x, xget -c 32 ${UP_MAX}x"
