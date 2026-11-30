"""Disposable reachable cache with file/FIFO-gated NAR failure controls."""

import http.server
import json
import pathlib
import socketserver

ROOT = pathlib.Path("/var/lib/input-cache")


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=str(ROOT), **kwargs)

    def do_GET(self):
        mode = pathlib.Path("/run/cache-mode").read_text().strip()
        if self.path.startswith("/nar/") and mode == "stall":
            pathlib.Path("/run/cache-stalled").touch()
            with open("/run/cache-release") as release:
                release.read()
        if self.path.startswith("/nar/") and mode in ["error", "stall"]:
            self.send_error(503)
        else:
            super().do_GET()

    def log_message(self, format, *args):  # noqa: A002 - stdlib override
        with open("/var/lib/cache-requests.jsonl", "a") as output:
            output.write(
                json.dumps({"peer": self.client_address[0], "message": format % args})
                + "\n"
            )


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    # Nix queries narinfo in parallel; avoid fixture listen-backlog drops.
    request_queue_size = 128
    daemon_threads = True


Server(("0.0.0.0", 8080), Handler).serve_forever()  # noqa: S104 - isolated VM network
