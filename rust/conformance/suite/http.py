"""A small HTTP/1.1 client over raw sockets.

It shows what an ordinary client hides: whether a chunked body ended with its last chunk, how the
body was cut into chunks, repeated headers, and interim responses. It also sends what an ordinary
client refuses to: partial bodies, wrong lengths, and aborted connections.
"""

import dataclasses
import json
import socket
import struct
import time


@dataclasses.dataclass
class Response:
    status: int
    reason: str
    headers: list  # (name, value) in the order received
    body: bytes = b""
    complete: bool = True  # the body ended as its framing promised
    chunks: list = dataclasses.field(default_factory=list)  # sizes, when chunked
    first_byte_at: float = 0.0
    finished_at: float = 0.0

    def all(self, name):
        return [value for key, value in self.headers if key.lower() == name.lower()]

    def header(self, name):
        values = self.all(name)
        if len(values) > 1:
            raise AssertionError(f"{name} was sent {len(values)} times: {values}")
        return values[0] if values else None

    @property
    def names(self):
        return {key.lower() for key, _ in self.headers}

    @property
    def media_type(self):
        value = self.header("content-type")
        return value.split(";")[0].strip().lower() if value else None

    def json(self):
        return json.loads(self.body)

    def __str__(self):
        text = self.body[:600]
        return f"HTTP {self.status} {self.headers} complete={self.complete} body={text!r}"


class NoResponse(Exception):
    """The connection ended before a complete response head."""


class Connection:
    def __init__(self, address, timeout=60.0):
        self.address = address
        self.socket = socket.create_connection(address, timeout=timeout)
        self.socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buffer = b""
        self.interim = []

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        self.socket.close()

    def abort(self):
        """Close with a reset instead of an orderly shutdown."""
        self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        self.socket.close()

    def send(self, data):
        self.socket.sendall(data)

    def send_head(self, method, path, headers=()):
        headers = list(headers.items()) if isinstance(headers, dict) else list(headers)
        if not any(name.lower() == "host" for name, _ in headers):
            headers.insert(0, ("Host", f"{self.address[0]}:{self.address[1]}"))
        lines = [f"{method} {path} HTTP/1.1"] + [f"{name}: {value}" for name, value in headers]
        self.send(("\r\n".join(lines) + "\r\n\r\n").encode("latin-1"))

    def send_request(self, method, path, headers=(), body=None):
        headers = list(headers.items()) if isinstance(headers, dict) else list(headers)
        if body is not None and not any(
            name.lower() in ("content-length", "transfer-encoding") for name, _ in headers
        ):
            headers.append(("Content-Length", str(len(body))))
        self.send_head(method, path, headers)
        if body:
            try:
                self.send(body)
            except (BrokenPipeError, ConnectionResetError):
                pass  # A server may refuse the body; its answer is what matters.

    def send_chunk(self, data):
        self.send(b"%x\r\n%s\r\n" % (len(data), data))

    def end_chunks(self):
        self.send(b"0\r\n\r\n")

    def _receive(self):
        try:
            data = self.socket.recv(262144)
        except ConnectionResetError:
            return False
        self.buffer += data
        return bool(data)

    def _line(self):
        while b"\r\n" not in self.buffer:
            if not self._receive():
                return None
        line, self.buffer = self.buffer.split(b"\r\n", 1)
        return line

    def read_head(self):
        """The response head; interim (1xx) responses are collected in `interim`."""
        while True:
            line = self._line()
            if line is None:
                raise NoResponse(f"the connection ended without a response ({self.buffer[:200]!r})")
            at = time.monotonic()
            version, status, *reason = line.decode("latin-1").split(" ", 2)
            if not version.startswith("HTTP/1."):
                raise NoResponse(f"not an HTTP/1.x status line: {line!r}")
            headers = []
            while True:
                line = self._line()
                if line is None:
                    raise NoResponse("the connection ended inside the response head")
                if not line:
                    break
                name, value = line.decode("latin-1").split(":", 1)
                headers.append((name, value.strip()))
            response = Response(int(status), reason[0] if reason else "", headers)
            response.first_byte_at = at
            if 100 <= response.status < 200:
                self.interim.append(response)
                continue
            return response

    def read_body(self, response, head=False):
        encoding = response.header("transfer-encoding")
        length = response.header("content-length")
        parts = []
        if head or response.status in (204, 304):
            pass
        elif encoding is not None and encoding.lower() == "chunked":
            response.complete = self._read_chunks(response, parts)
        elif length is not None:
            remaining = int(length)
            while len(self.buffer) < remaining and self._receive():
                pass
            parts.append(self.buffer[:remaining])
            self.buffer = self.buffer[remaining:]
            response.complete = len(parts[0]) == remaining
        else:
            while self._receive():
                pass
            parts.append(self.buffer)
            self.buffer = b""
        response.body = b"".join(parts)
        response.finished_at = time.monotonic()
        return response

    def _read_chunks(self, response, parts):
        while True:
            line = self._line()
            if line is None:
                return False
            size = int(line.split(b";")[0], 16)
            pieces, have = [self.buffer], len(self.buffer)
            while have < size + 2:
                self.buffer = b""
                if not self._receive():
                    parts.append(b"".join(pieces)[:size])
                    return False
                pieces.append(self.buffer)
                have += len(self.buffer)
            data = b"".join(pieces)
            self.buffer = data[size + 2:]
            if data[size:size + 2] != b"\r\n":
                raise AssertionError("a chunk does not end with CRLF")
            if size == 0:
                return True
            parts.append(data[:size])
            response.chunks.append(size)

    def read_response(self, head=False):
        return self.read_body(self.read_head(), head=head)

    def closed_by_server(self, timeout=5.0):
        """Whether the server closes the connection within `timeout`, with nothing left to read."""
        self.socket.settimeout(timeout)
        try:
            return not self._receive()
        except TimeoutError:
            return False
