"""A small site and a stand-in for Spider Cloud, for the package tests.

Prints its port, then serves until it is stopped. The site is under any path.
`POST /crawl` and `POST /scrape` answer as the API does, and requests for a
full URL are proxied ones. `GET /_seen` returns what was received.
"""

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

LINKS = {"/": ["/about", "/blog", "/books", "/resume", "/blocked"], "/blog": ["/blog/1", "/blog/2"]}
# Not linked from the start page. Enough pages to overflow a buffer.
LINKS["/many"] = [f"/many/{i}" for i in range(1500)]
seen = []


def page(path):
    links = "".join(f'<a href="{link}">{link}</a>' for link in LINKS.get(path, []))
    return f"<html><head><title>Page {path}</title></head><body><h1>Page {path}</h1><p>{'text ' * 20}</p>{links}</body></html>"


def path_of(url):
    return urlsplit(url).path or "/"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status, kind, body):
        data = body.encode()
        self.send_response(status)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/_seen":
            return self.reply(200, "application/json", json.dumps(seen))
        proxied = self.path.startswith("http://")
        path = path_of(self.path)
        seen.append({"kind": "proxy" if proxied else "site", "path": path})
        if proxied and path == "/blocked":
            return self.reply(403, "text/html", "<html><body>denied</body></html>")
        self.reply(200, "text/html; charset=utf-8", page(path))

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        path = path_of(body["url"])
        seen.append({"kind": "api", "path": path, "route": self.path})
        if self.headers["authorization"] != "Bearer good-key":
            return self.reply(401, "application/json", '{"error": "bad key"}')
        result = [{"content": page(path), "status": 200, "error": None, "url": body["url"]}]
        self.reply(200, "application/json", json.dumps(result))

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    print(server.server_port, flush=True)
    server.serve_forever()
