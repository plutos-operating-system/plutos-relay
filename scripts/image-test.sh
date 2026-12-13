#!/bin/sh
# Builds the relay image, runs it, and checks it answers /healthz, runs as a
# normal user and keeps nothing on disk. Prints RELAY TEST OK. Needs Docker.
#   scripts/image-test.sh
set -eu
cd "$(dirname "$0")/.."
docker build -t plutos-relay .
cid=$(docker run -d -p 127.0.0.1:18080:8080 plutos-relay)
trap 'docker rm -f "$cid" >/dev/null 2>&1 || true' EXIT
out=""
for _ in $(seq 1 30); do
  out=$(curl -fsS http://127.0.0.1:18080/healthz 2>/dev/null) && break
  sleep 1
done
[ "$out" = "ok" ] || { echo "FAIL: /healthz said '$out'"; docker logs "$cid" || true; exit 1; }
uid=$(docker exec "$cid" id -u)
[ "$uid" != "0" ] || { echo "FAIL: the relay runs as root"; exit 1; }
# Nothing it could have written to disk: its filesystem has no changes.
changes=$(docker diff "$cid" | wc -l)
[ "$changes" = "0" ] || { echo "FAIL: the relay wrote $changes files"; docker diff "$cid"; exit 1; }
echo "RELAY TEST OK"
