"""Observe an owned loopback Ollama connection without changing message bytes."""

import base64
import contextlib
import hashlib
import http.server
import json
import threading
import time
import urllib.error
import urllib.request


@contextlib.contextmanager
def generation_trace(upstream_port, destination):
    if destination is None:
        yield upstream_port
        return
    destination.parent.mkdir(parents=True, exist_ok=True)
    lock = threading.Lock()
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    class Handler(http.server.BaseHTTPRequestHandler):
        def relay(self):
            if self.path not in ("/api/status", "/api/tags", "/api/generate"):
                self.send_error(404)
                return
            length = int(self.headers.get("Content-Length", "0"))
            if not 0 <= length <= 256 * 1024:
                self.send_error(413)
                return
            body = self.rfile.read(length)
            request = urllib.request.Request(
                f"http://127.0.0.1:{upstream_port}{self.path}",
                data=body if self.command == "POST" else None,
                headers={
                    "Content-Type": self.headers.get("Content-Type", "application/json")
                },
                method=self.command,
            )
            started = time.time_ns()
            try:
                response = opener.open(request, timeout=95)
            except urllib.error.HTTPError as error:
                response = error
            except OSError as error:
                record = {
                    "method": self.command,
                    "path": self.path,
                    "started_unix_ns": started,
                    "completed_unix_ns": time.time_ns(),
                    "transport_error": repr(error),
                    "request_sha256": hashlib.sha256(body).hexdigest(),
                }
                with lock, destination.open("a", encoding="utf-8") as output:
                    output.write(json.dumps(record) + "\n")
                self.send_error(502, str(error))
                return
            with response:
                payload = response.read()
                status = response.status
                content_type = response.headers.get("Content-Type", "application/json")
            record = {
                "method": self.command,
                "path": self.path,
                "status": status,
                "started_unix_ns": started,
                "completed_unix_ns": time.time_ns(),
                "request_sha256": hashlib.sha256(body).hexdigest(),
                "response_sha256": hashlib.sha256(payload).hexdigest(),
                "request_base64": base64.b64encode(body).decode("ascii"),
                "response_base64": base64.b64encode(payload).decode("ascii"),
            }
            with lock, destination.open("a", encoding="utf-8") as output:
                output.write(json.dumps(record) + "\n")
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
            self.close_connection = True

        do_GET = relay
        do_POST = relay

        def log_message(self, *args):
            pass

    with destination.open("x", encoding="utf-8") as output:
        output.write(
            json.dumps(
                {
                    "kind": "trace_provenance",
                    "upstream": "loopback",
                    "upstream_port": upstream_port,
                    "scope": "Byte-identical request/response observation of status, tags and generation endpoints, including private provider review calls and transport failures. Source attribution is retained in the associated QA result.",
                }
            )
            + "\n"
        )
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server.server_address[1]
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
