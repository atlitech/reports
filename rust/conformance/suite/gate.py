"""Documents whose conversion a test starts, observes, and finishes on its own schedule.

A held document loads a script from this listener, which answers only once the test releases it. The
script blocks the parser, so the conversion runs exactly as long as the test wants, and its request
proves that the conversion runs. That replaces sleeping and hoping. (An image would not do for the
.NET server: see "Waiting for load" in NOTES.md.) The server under test must allow it: ENV selects unrestricted
networking. `pages` serves documents of the test's own, for
navigation and for storage, which need an origin.
"""

import http.server
import threading

from .server import Target, bind_address

ENV = {"ReportsEngine__Network__Mode": "Unrestricted"}
IMAGE = b'<svg xmlns="http://www.w3.org/2000/svg" width="96" height="96"><rect width="96" height="96" fill="#00f"/></svg>'


class Gate:
    def __init__(self):
        self._lock = threading.Condition()
        self._released = set()
        self.started = []  # names, in the order their documents ran
        self.pages = {}  # name: (media type, body, more headers), answered at once
        gate = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                name = self.path.split("?")[0].strip("/")
                if name in gate.pages:
                    media_type, body, *headers = gate.pages[name]
                    with gate._lock:
                        gate.started.append(name)
                    self.reply(media_type, body.encode(), headers)
                    return
                with gate._lock:
                    if not gate._closed:
                        gate.started.append(name)
                    gate._lock.notify_all()
                    gate._lock.wait_for(lambda: gate._closed or name in gate._released, 120)
                if name.startswith("image"):
                    self.reply("image/svg+xml", IMAGE, [])
                else:
                    self.reply("text/javascript", b"", [])

            def reply(self, media_type, body, headers):
                try:
                    self.send_response(200)
                    for name, value in [("Content-Type", media_type), *headers]:
                        self.send_header(name, value)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                except OSError:
                    pass  # The page is gone: the conversion was canceled or the browser killed.

            def log_message(self, *_):
                pass

        self._closed = False
        self._server = http.server.ThreadingHTTPServer((bind_address(), 0), Handler)
        self._server.daemon_threads = True
        threading.Thread(target=self._server.serve_forever, args=(0.05,), daemon=True).start()
        self.url = f"http://{Target.host()}:{self._server.server_port}"

    def document(self, name, body=""):
        return f'<!DOCTYPE html><title>{name}</title><script src="{self.url}/{name}"></script>{body}'

    def wait_started(self, name, timeout=30):
        with self._lock:
            if not self._lock.wait_for(lambda: name in self.started, timeout):
                raise AssertionError(f"the conversion of {name!r} did not start; started: {self.started}")

    def has_started(self, name):
        with self._lock:
            return name in self.started

    def release(self, *names):
        with self._lock:
            self._released.update(names)
            self._lock.notify_all()

    def close(self):
        with self._lock:
            self._closed = True
            self._lock.notify_all()
        self._server.shutdown()
        self._server.server_close()
