#!/usr/bin/env bash
# Memory of an image at rest, at its peak under load, and after it: what Kubernetes counts (cgroup v2), in MiB.
#   [MEMORY=250m] [CALLERS=64] checks/memory.sh <image>        about 40 s; run it for two images at once to compare them
set -euo pipefail
image="${1:?image to measure}"
name="memory-$$-$RANDOM"
cleanup() {
  docker rm -f "$name-cache" "$name-redis" "$name-load" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT
docker network create "$name" >/dev/null
docker run -d --name "$name-redis" --network "$name" --network-alias redis redis:7-alpine --save '' >/dev/null
id=$(docker run -d --name "$name-cache" --network "$name" --network-alias cache --memory "${MEMORY:-250m}" --cpus 2 \
  -e DOTNET_GCHeapHardLimitPercent=0x32 -e ConnectionStrings__Redis=redis:6379,abortConnect=false "$image")
cgroup="/sys/fs/cgroup/system.slice/docker-$id.scope"
working_set() { echo $((($(cat "$cgroup/memory.current") - $(awk '$1 == "inactive_file" {print $2}' "$cgroup/memory.stat")) / 1048576)); }

sleep 8
[ -e "$cgroup" ] || { docker logs "$name-cache" 2>&1 | tail -5 >&2; echo "$image stopped, or this is not a systemd cgroup v2 host" >&2; exit 1; }
idle=$(working_set)
docker run -d -i --name "$name-load" -e CALLERS="${CALLERS:-64}" --network "$name" --network-alias upstream python:3-alpine python -c '
import http.client, http.server, os, random, threading, time
SIZES = [2_000] * 6 + [50_000] * 3 + [1_000_000]
class Upstream(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        size = int(self.path.split("/")[1])
        self.send_response(200); self.send_header("Content-Length", str(size)); self.end_headers(); self.wfile.write(b"x" * size)
    def log_message(self, *_): pass
class Server(http.server.ThreadingHTTPServer): request_queue_size = 256
threading.Thread(target=Server(("", 8080), Upstream).serve_forever, daemon=True).start()
end, times, failed = time.time() + 20, [], []
def caller():
    connection = http.client.HTTPConnection("cache", 8080)
    while time.time() < end:
        start = time.time()
        connection.request("GET", f"/cache?url=http://upstream:8080/{random.choice(SIZES)}/{random.randrange(300)}&ttl=2")
        reply = connection.getresponse(); reply.read()
        times.append(time.time() - start)
        if reply.status != 200: failed.append(reply.status)
threads = [threading.Thread(target=caller) for _ in range(int(os.environ["CALLERS"]))]
[t.start() for t in threads]; [t.join() for t in threads]
print(f"{len(times)} requests, {len(failed)} failed", flush=True)' >/dev/null
peak=0
while [ "$(docker inspect -f '{{.State.Running}}' "$name-load")" = true ]; do
  [ -e "$cgroup" ] || { echo "$image: idle $idle, peak $peak MiB, then it died: $(docker inspect -f 'exit {{.State.ExitCode}}, OOM killed {{.State.OOMKilled}}' "$name-cache")"; exit 1; }
  now=$(working_set); [ "$now" -gt "$peak" ] && peak=$now
  sleep 0.2
done
sleep 5
echo "$image: idle $idle, peak $peak, after $(working_set) MiB; $(docker logs "$name-load" 2>&1 | tail -1)"
