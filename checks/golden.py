"""Sends every case to the cache at http://cache:8080 and prints, as JSON, what the upstream received, what the caller got
and what Redis holds. Runs in a container that is itself the upstream (http://upstream:8080); see golden.sh."""
import http.client, http.server, json, socket, sys, threading, time

U = "http%3A%2F%2Fupstream%3A8080"
JSON = {"Content-Type": "application/json"}


def get(name, target, sent=None, **response):
    return {"name": name, "method": "GET", "target": target, "headers": sent or {}, "body": "", "response": response}


def send(name, target, body, sent=JSON, method="POST", **response):
    return {"name": name, "method": method, "target": target, "headers": sent, "body": body, "response": response}


def cache_control(value):
    return {"headers": {"Cache-Control": value}}


CASES = [
    # The upstream URL and the key.
    get("plain", f"/cache?url={U}%2Fplain"),
    get("no path", f"/cache?url={U}"),
    get("scheme-less", "/cache?url=upstream%3A8080%2Fbare"),
    get("unencoded url", "/cache?url=http://upstream:8080/raw&a=1"),
    get("host and scheme case", "/cache?url=HTTP%3A%2F%2FUpStream%3A8080%2FCase"),
    get("dot segments", f"/cache?url={U}%2Fa%2F..%2Fb%2F.%2Fc"),
    get("encoded path", f"/cache?url={U}%2Fa%2520b%2Fc%252Fd"),
    get("space and unicode in path", f"/cache?url={U}%2Fa%20b%2F%C3%A9"),
    get("fragment", f"/cache?url={U}%2Ffrag%3Fa%3D1%23top"),
    get("query inside url", f"/cache?url={U}%2Fq%3Fpage%3D2%26x%3D1&y=3"),
    get("query inside url as cacheVar", f"/cache?url={U}%2Fq2%3Fpage%3D2&cacheVar=page"),
    get("same name inside and outside", f"/cache?url={U}%2Fq3%3Fa%3D1&a=2&cacheVar=a"),
    get("repeated and interleaved", f"/cache?url={U}%2Fmulti&a=1&b=2&a=3&cacheVar=a"),
    get("names differing in case", f"/cache?url={U}%2Fcase&Brand=x&brand=y&cacheVar=BRAND"),
    get("reserved names in another case", f"/cache?URL={U}%2Fres&CACHEVAR=a&TTL=77&a=1"),
    get("empty values", f"/cache?url={U}%2Fempty&a=&b&&c=1&cacheVar=a&cacheVar=b&cacheVar="),
    get("missing cacheVar", f"/cache?url={U}%2Fmissing&cacheVar=nope&cacheHeader=X-Nope"),
    get("cacheVar order", f"/cache?url={U}%2Forder&cacheVar=b&cacheVar=a&cacheVar=C&a=1&b=2&c=3"),
    get("plus, percent and symbols", f"/cache?url={U}%2Fsym&a=1+2&b=%2B%26%3D%25%23&c=!$'()*,;:@/?~-._[]&cacheVar=a&cacheVar=b&cacheVar=c"),
    get("unicode value", f"/cache?url={U}%2Funi&name=%C3%A9%E2%82%AC%F0%9F%8E%B2&cacheVar=name"),
    get("equals in value", f"/cache?url={U}%2Feq&a=b=c&cacheVar=a"),
    get("bad percent", f"/cache?url={U}%2Fpct&a=100%&b=%zz&cacheVar=a&cacheVar=b"),
    get("path case and trailing slash", f"/Cache/?url={U}%2Froute"),
    get("headers", f"/cache?url={U}%2Fheaders&cacheHeader=X-User&cacheHeader=x-b",
        {"X-User": "42", "X-B": "b", "X-Trace": "t", "Authorization": "Bearer a", "Cookie": "c=1", "User-Agent": "ua", "Accept": "text/x",
         "Content-Type": "text/plain", "TE": "trailers", "Keep-Alive": "5", "Proxy-Connection": "x", "Accept-Encoding": "gzip"}),
    # Bodies.
    send("json", f"/cache?url={U}%2Fjson&cacheVar=s&cacheVar=n&cacheVar=t&cacheVar=f&cacheVar=z&cacheVar=o&cacheVar=S",
         '{"s":"a\\u00e9\\n","n":1.50,"t":true,"f":false,"z":null,"o":{"a":1}}'),
    send("number forms", f"/cache?url={U}%2Fnum&cacheVar=a&cacheVar=b&cacheVar=c&cacheVar=d", '{"a":1E5,"b":1e-7,"c":123456789012345678901234567890,"d":-0.0}'),
    send("query beats body", f"/cache?url={U}%2Fboth&cacheVar=a&a=q", '{"a":"body"}'),
    send("duplicate fields", f"/cache?url={U}%2Fdup&cacheVar=a", '{"a":"1","a":"2"}'),
    send("put", f"/cache?url={U}%2Fput&cacheVar=id", '{"id":"1"}', method="PUT"),
    send("problem json", f"/cache?url={U}%2Fpj&cacheVar=id", '{"id":"1"}', {"Content-Type": "application/vnd.x+JSON; charset=utf-8"}),
    send("array body", f"/cache?url={U}%2Farray", "[1]"),
    send("text body", f"/cache?url={U}%2Ftext", "hello", {"Content-Type": "text/plain"}),
    send("invalid json", f"/cache?url={U}%2Finvalid", '{"a":1,}'),
    send("empty body", f"/cache?url={U}%2Fnobody", ""),
    # Time to live.
    get("ttl", f"/cache?url={U}%2Fttl&ttl=100", **cache_control("max-age=5")),
    get("ttl with a space and sign", f"/cache?url={U}%2Fttl2&ttl=%20%2B9"),
    get("ttl zero", f"/cache?url={U}%2Fttl3&ttl=0"),
    get("ttl not a number", f"/cache?url={U}%2Fttl4&ttl=5s"),
    get("max-age", f"/cache?url={U}%2Fma", **cache_control("public, max-age=120")),
    get("s-maxage", f"/cache?url={U}%2Fsma", **cache_control("max-age=10, S-MaxAge=60")),
    get("max-age zero", f"/cache?url={U}%2Fma0", **cache_control("max-age=0")),
    get("s-maxage zero", f"/cache?url={U}%2Fsma0", **cache_control("s-maxage=0, max-age=9")),
    get("max-age zero and ttl", f"/cache?url={U}%2Fma0t&ttl=7", **cache_control("max-age=0")),
    get("no-store", f"/cache?url={U}%2Fns&ttl=100", **cache_control("no-store")),
    get("private field", f"/cache?url={U}%2Fpf", **cache_control('private="x-a, x-b", max-age=9')),
    get("no-cache field", f"/cache?url={U}%2Fncf", **cache_control('no-cache="set-cookie"')),
    get("unknown directive", f"/cache?url={U}%2Fud", **cache_control('must-revalidate, x="a, b", max-age=11')),
    get("malformed max-age", f"/cache?url={U}%2Fmm", **cache_control("max-age=abc")),
    # Replies.
    get("content type", f"/cache?url={U}%2Fct", headers={"Content-Type": "application/json; charset=utf-8"}, body='{"ok":true}'),
    get("no content type", f"/cache?url={U}%2Fnct", headers={"Content-Type": None}),
    get("created", f"/cache?url={U}%2Fcreated", status=201),
    get("no content", f"/cache?url={U}%2F204", status=204, body=""),
    get("not found", f"/cache?url={U}%2F404", status=404),
    get("server error", f"/cache?url={U}%2F500", status=500),
    get("redirect", f"/cache?url={U}%2Fmoved", {"X-Trace": "t"}, status=302, headers={"Location": "/target?x=1"}),
    send("redirected post", f"/cache?url={U}%2Fpmoved", '{"a":1}', status=302, headers={"Location": "/target"}),
    send("307 post", f"/cache?url={U}%2Fpmoved7", '{"a":1}', status=307, headers={"Location": "/target"}),
    # Not the upstream's answer.
    get("missing url", "/cache"),
    get("blank url", "/cache?url=%20"),
    get("unsupported scheme", "/cache?url=ftp%3A%2F%2Fupstream%2Fx"),
    get("unknown path", "/nope"),
    send("delete", f"/cache?url={U}%2Fdel", "", {}, "DELETE"),
    send("head", f"/cache?url={U}%2Fhead", "", {}, "HEAD"),
]

# Set by the client library or by tracing, so not the cache's contract.
IGNORED = {"traceparent", "tracestate", "accept-encoding", "request-id"}
seen, current = [], {}


class Upstream(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def handle_one(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        headers = sorted([k.lower(), v] for k, v in self.headers.items() if k.lower() not in IGNORED and [k.lower(), v] != ["accept", "*/*"])
        seen.append({"method": self.command, "target": self.path, "headers": headers, "body": body})
        response = {} if self.path.startswith("/target") else current
        payload = response.get("body", "answer").encode()
        self.send_response(response.get("status", 200))
        for k, v in {"Content-Type": "text/plain", **response.get("headers", {})}.items():
            if v is not None:
                self.send_header(k, v)
        if response.get("status") != 204:
            self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    do_GET = do_POST = do_PUT = do_DELETE = do_HEAD = handle_one

    def log_message(self, *_):
        pass


class Redis:
    def __init__(self):
        self.file = socket.create_connection(("redis", 6379)).makefile("rwb")

    def __call__(self, *args):
        self.file.write(b"*%d\r\n" % len(args) + b"".join(b"$%d\r\n%s\r\n" % (len(a), a) for a in (x.encode() for x in args)))
        self.file.flush()
        return self.read()

    def read(self):
        line = self.file.readline()[:-2]
        kind, rest = line[:1], line[1:]
        if kind == b"$":
            return None if rest == b"-1" else self.file.read(int(rest) + 2)[:-2].decode()
        if kind == b"*":
            return [self.read() for _ in range(int(rest))]
        return int(rest) if kind == b":" else rest.decode()


def ask(case):
    connection = http.client.HTTPConnection("cache", 8080, timeout=30)
    connection.putrequest(case["method"], case["target"], skip_accept_encoding=True)
    body = case["body"].encode()
    for k, v in case["headers"].items():
        connection.putheader(k, v)
    if case["method"] in ("POST", "PUT"):
        connection.putheader("Content-Length", str(len(body)))
    connection.endheaders(body)
    reply = connection.getresponse()
    kept = {k: reply.headers[k] for k in ("X-Cache", "Age", "Content-Type", "Allow") if reply.headers[k] is not None}
    if reply.headers["X-Cache"] is None:
        kept.pop("Content-Type", None)  # the cache's own messages
    return {"status": reply.status, "headers": kept, "body": reply.read().decode()}


def stored(redis):
    entries = []
    for key in sorted(redis("KEYS", "*")):
        value, ttl = redis("GET", key), redis("TTL", key)
        if key.endswith(":m"):
            at, rest = value.split("|", 1)
            assert abs(int(at) / 1e7 - 62135596800 - time.time()) < 60, value
            value = "<now>|" + rest
        entries.append([key, value, round(ttl / 5) * 5])
    return entries


def main():
    threading.Thread(target=http.server.ThreadingHTTPServer(("", 8080), Upstream).serve_forever, daemon=True).start()
    redis, results = Redis(), []
    for _ in range(100):
        try:
            if ask(get("", "/health"))["status"] == 200:
                break
        except OSError:
            pass
        time.sleep(0.3)
    for case in CASES:
        redis("FLUSHALL")
        seen.clear()
        current.clear()
        current.update(case["response"])
        first = ask(case)
        upstream = list(seen)
        second = ask(case)
        second["headers"].pop("Age", None)
        results.append({"case": case, "upstream": upstream, "first": first, "second": second, "upstreamCallsForBoth": len(seen), "redis": stored(redis)})
    json.dump(results, sys.stdout, indent=1, ensure_ascii=False)
    print()


main()
