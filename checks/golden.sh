#!/usr/bin/env bash
# Prints what an image does with every case in golden.py.   checks/golden.sh <image>
# golden/requests.json is this output for the last .NET image, bklooste/http-rediscache:0.1.27.
# With an OTLP endpoint that does not answer: that must not matter to a caller.
set -euo pipefail
image="${1:?image to check}"
name="golden-$$-$RANDOM"
cd "$(dirname "$0")"
cleanup() {
  docker rm -f "$name-cache" "$name-redis" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT
docker network create "$name" >/dev/null
docker run -d --name "$name-redis" --network "$name" --network-alias redis redis:7-alpine >/dev/null
docker run -d --name "$name-cache" --network "$name" --network-alias cache --read-only \
  -e ConnectionStrings__Redis=redis:6379,abortConnect=false -e OTEL_EXPORTER_OTLP_ENDPOINT=http://redis:4317 "$image" >/dev/null
docker run --rm -i --network "$name" --network-alias upstream python:3-alpine python - < golden.py || { docker logs "$name-cache" >&2; exit 1; }
