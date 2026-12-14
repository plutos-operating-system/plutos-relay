#!/usr/bin/env bash
# Starts deploy/ (relay + Caddy) for RELAY_HOST=localhost, where Caddy uses its
# own local certificate, and checks: /healthz answers ok over https, a room
# path upgrades to a WebSocket, anything else is 404, and the proxy wrote no
# access log line. Prints DEPLOY TEST OK.
set -euo pipefail
cd "$(dirname "$0")/../deploy"
export RELAY_HOST=localhost
cleanup() { docker compose down -v >/dev/null 2>&1 || true; }
trap cleanup EXIT
docker compose up -d --build
ok=""
for _ in $(seq 1 60); do
  if [ "$(curl -sk --max-time 3 https://localhost/healthz || true)" = "ok" ]; then ok=1; break; fi
  sleep 2
done
[ -n "$ok" ] || { docker compose logs; echo "healthz never answered over https"; exit 1; }
room=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
code=$(curl -sk --http1.1 --max-time 3 -o /dev/null -w '%{http_code}' \
  -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' \
  -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' "https://localhost/r/$room" || true)
[ "$code" = "101" ] || { echo "room upgrade: got $code, want 101"; exit 1; }
code=$(curl -sk --max-time 3 -o /dev/null -w '%{http_code}' https://localhost/anything)
[ "$code" = "404" ] || { echo "other paths: got $code, want 404"; exit 1; }
if docker compose logs caddy 2>&1 | grep -q "$room"; then
  echo "the proxy logged a room id"; exit 1
fi
echo "DEPLOY TEST OK"
