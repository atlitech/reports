"""A fake renderer (or provisioning service) that answers whatever a test tells it to, byte by byte."""

import dataclasses
import json
import socket
import threading

from .server import Target, bind_address

PDF = b"%PDF-1.4 a small document\n%%EOF\n"


@dataclasses.dataclass
class Request:
    method: str
    path: str
    headers: list
    body: bytes

    def header(self, name):
        return next((value for key, value in self.headers if key.lower() == name.lower()), None)


def reply(status, body=b"", content_type="application/problem+json", headers=()):
    """A complete response with a length."""
    if isinstance(body, (dict, list)):
        body = json.dumps(body).encode()
    elif isinstance(body, str):
        body = body.encode()
    lines = [f"HTTP/1.1 {status} Status", f"Content-Length: {len(body)}", "Connection: close"]
    lines += [f"Content-Type: {content_type}"] if content_type else []
    lines += [f"{name}: {value}" for name, value in headers]
    return "\r\n".join(lines).encode() + b"\r\n\r\n" + body


def problem(status, kind=None, detail=None):
    members = {"kind": kind, "detail": detail}
    return reply(status, {name: value for name, value in members.items() if value is not None})


def pdf_head(framing="Transfer-Encoding: chunked"):
    lines = ["HTTP/1.1 200 OK", "Content-Type: application/pdf", "Connection: close"] + ([framing] if framing else [])
    return "\r\n".join(lines).encode() + b"\r\n\r\n"


def chunk(data):
    return b"%x\r\n%s\r\n" % (len(data), data)


class Peer:
    """The connection of one request, for answers that `reply` cannot express."""

    def __init__(self, connection):
        self._socket = connection

    def send(self, data):
        self._socket.sendall(data)

    def closed_within(self, seconds):
        """Whether the caller closes the connection within `seconds`."""
        self._socket.settimeout(seconds)
        try:
            return not self._socket.recv(1)
        except TimeoutError:
            return False
        except OSError:
            return True


class FakeRenderer:
    """Serves each path's `answers`: bytes, or a function of (request, peer) that may return bytes.

    A list gives one answer after another, the last one repeating. The connection closes after each
    answer, and the answers say so, lest a client send its next request into the closing one. Tenants share one listener: `url("acme")` is the renderer whose answer is `on["acme"]`.
    """

    def __init__(self):
        self.on = {}
        self.requests = []
        self.changed = threading.Condition()
        self._listener = socket.create_server((bind_address(), 0), backlog=128)
        self.port = self._listener.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()

    def url(self, name):
        return f"http://{Target.host()}:{self.port}/{name}"

    def to(self, name):
        with self.changed:
            return [r for r in self.requests if r.path.split("/")[1] == name]

    def wait_for(self, name, count=1, timeout=20):
        with self.changed:
            if not self.changed.wait_for(lambda: len([r for r in self.requests if r.path.split("/")[1] == name]) >= count, timeout):
                raise AssertionError(f"{name} received {len(self.to(name))} requests, not {count}")

    def close(self):
        self._listener.close()

    def _accept(self):
        while True:
            try:
                connection, _ = self._listener.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(connection,), daemon=True).start()

    def _serve(self, connection):
        with connection:
            try:
                request = self._read(connection.makefile("rb"))
                if request is None:
                    return
                name = request.path.split("/")[1]
                with self.changed:
                    self.requests.append(request)
                    answer = self.on.get(name, reply(200, PDF, "application/pdf"))
                    if isinstance(answer, list):
                        answer = answer.pop(0) if len(answer) > 1 else answer[0]
                    self.changed.notify_all()
                if callable(answer):
                    answer = answer(request, Peer(connection))
                if answer:
                    connection.sendall(answer)
                    connection.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    @staticmethod
    def _read(stream):
        line = stream.readline().decode("latin-1").split()
        if len(line) != 3:
            return None
        headers = []
        while (header := stream.readline().decode("latin-1").rstrip("\r\n")):
            name, value = header.split(":", 1)
            headers.append((name, value.strip()))
        request = Request(line[0], line[1], headers, b"")
        if (request.header("transfer-encoding") or "").lower() == "chunked":
            while size := int(stream.readline().split(b";")[0], 16):
                request.body += stream.read(size)
                stream.readline()
            stream.readline()
        else:
            request.body = stream.read(int(request.header("content-length") or 0))
        return request
