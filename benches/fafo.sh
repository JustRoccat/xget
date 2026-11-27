#!/usr/bin/env bash
# benches/fafo.sh — macierz trybów etapu 5 (FAFO) na throttlowanym serwerze.
#
# Tryby: curl (1 poł.) | xget -c 1 | -c 8 | -c 32 | adaptacyjnie (domyślnie) |
# --http3 (fallback do H2/1.1, zero błędów) | mirror x2 (dwa serwery).
# Serwer = benches/throttle_server.py z limitem NA POŁĄCZENIE.
# Wyniki: czas, MiB/s, sha256, zwycięzca. Wnioski lądują w FAFO.md.
#
# Zmienne: PORT (domyślnie 8940), RATE_MIB (domyślnie 10), FILE_MB (domyślnie 64).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
PORT="${PORT:-8940}"
PORT2="$((PORT + 1))"
RATE_MIB="${RATE_MIB:-10}"
FILE_MB="${FILE_MB:-64}"
URL="http://127.0.0.1:${PORT}/big${FILE_MB}m.bin"
URL2="http://127.0.0.1:${PORT2}/big${FILE_MB}m.bin"

XGET_BIN="$ROOT/target/release/xget"

echo "== budowanie xget (release) =="
cargo build --release --manifest-path "$ROOT/Cargo.toml"

if RUSTFLAGS='--cfg reqwest_unstable' cargo build --release --manifest-path "$ROOT/Cargo.toml" --features http3 2>/dev/null; then
  XGET_H3="$ROOT/target/release/xget"
  H3_OK=1
else
  echo "!! build --features http3 nieudany — tryb H3 pominięty (to też wynik: graceful skip)"
  XGET_H3="$XGET_BIN"
  H3_OK=0
fi

command -v curl >/dev/null || { echo "brak curl w PATH"; exit 1; }

TMP="$(mktemp -d)"
SRV="$TMP/srv"
mkdir -p "$SRV"
trap 'kill "${SERVER_PID:-}" "${SERVER2_PID:-}" 2>/dev/null || true; rm -rf "$TMP"' EXIT

echo "== plik testowy ${FILE_MB} MiB =="
dd if=/dev/urandom of="$SRV/big${FILE_MB}m.bin" bs=1M count="$FILE_MB" status=none
EXPECTED_SHA="$(sha256sum "$SRV/big${FILE_MB}m.bin" | cut -d' ' -f1)"

echo "== start serwerów (throttle ${RATE_MIB} MiB/s na połączenie, porty $PORT/$PORT2) =="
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

export XGET_CONFIG="$TMP/config.json"
export XGET_STATE="$TMP/state.json"

now() { date +%s.%N; }
speed() { # $1 = sekundy -> MiB/s
  awk -v s="$1" -v m="$FILE_MB" 'BEGIN { printf "%.2f", m / s }'
}
check() { # $1 = plik -> OK/FAIL
  got="$(sha256sum "$1" | cut -d' ' -f1)"
  if [ "$got" = "$EXPECTED_SHA" ]; then echo "sha256 OK"; else echo "sha256 FAIL"; fi
}

declare -a NAMES=() TIMES=() SPEEDS=() CHECKS=()

run_case() { # nazwa, plik_wynikowy, reszta komendy...
  local name="$1"; shift
  local out="$1"; shift
  echo "== $name =="
  t0=$(now)
  # shellcheck disable=SC2068
  "$@" >/dev/null 2>"$out.log" || { echo "$name: BŁĄD"; tail -20 "$out.log"; exit 1; }
  t1=$(now)
  T=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')
  S=$(speed "$T")
  C=$(check "$out")
  echo "   czas: ${T} s, prędkość: ${S} MiB/s, ${C}"
  NAMES+=("$name"); TIMES+=("$T"); SPEEDS+=("$S"); CHECKS+=("$C")
}

run_case "curl (1 połączenie)"  "$TMP/curl.bin"  curl -s -o "$TMP/curl.bin" "$URL"
run_case "xget -c 1"             "$TMP/c1.bin"    "$XGET_BIN" add -c 1 -o "$TMP/c1.bin" "$URL"
run_case "xget -c 8"             "$TMP/c8.bin"    "$XGET_BIN" add -c 8 -o "$TMP/c8.bin" "$URL"
run_case "xget -c 32"            "$TMP/c32.bin"   "$XGET_BIN" add -c 32 -o "$TMP/c32.bin" "$URL"
run_case "xget adaptacyjnie"     "$TMP/ad.bin"    "$XGET_BIN" add -o "$TMP/ad.bin" "$URL"
if [ "$H3_OK" = 1 ]; then
  run_case "xget --http3"        "$TMP/h3.bin"    "$XGET_H3" add --http3 -o "$TMP/h3.bin" "$URL"
else
  run_case "xget --http3 (fallback, binarka bez H3)" "$TMP/h3.bin" "$XGET_BIN" add --http3 -o "$TMP/h3.bin" "$URL"
fi
run_case "xget mirror x2"        "$TMP/mx.bin"    "$XGET_BIN" add --mirror "$URL2" -o "$TMP/mx.bin" "$URL"

WINNER="${NAMES[0]}"
WIN_T="${TIMES[0]}"
for i in "${!NAMES[@]}"; do
  if awk "BEGIN { exit !( ${TIMES[$i]} < $WIN_T ) }"; then WINNER="${NAMES[$i]}"; WIN_T="${TIMES[$i]}"; fi
done

echo ""
echo "================ wyniki FAFO (plik ${FILE_MB} MiB, throttle ${RATE_MIB} MiB/s/połączenie) ================"
printf "%-38s %10s %16s  %s\n" "tryb" "czas" "prędkość" "integralność"
for i in "${!NAMES[@]}"; do
  printf "%-38s %10s %16s  %s\n" "${NAMES[$i]}" "${TIMES[$i]} s" "${SPEEDS[$i]} MiB/s" "${CHECKS[$i]}"
done
echo "--------------------------------------------------------------------------------"
echo "zwycięzca: $WINNER"
