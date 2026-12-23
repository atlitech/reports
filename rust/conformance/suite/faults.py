"""Damages the traffic between the suite and the server, to prove that the tests notice.

A small proxy in front of the server rewrites the requests, or the first response on a connection,
before passing it on. selfcheck.py says which tests must fail under which fault.
"""

import re
import socket
import threading


def _head(edit):
    """A fault that edits the response head."""

    def change(head, body):
        return edit(head), body

    return change


def _replace(pattern, replacement):
    return _head(lambda head: re.sub(pattern, replacement, head, flags=re.I))


def _dechunk(head, body):
    data, rest = b"", body
    while True:
        size, rest = rest.split(b"\r\n", 1)
        if int(size, 16) == 0:
            break
        data, rest = data + rest[:int(size, 16)], rest[int(size, 16) + 2:]
    return re.sub(rb"transfer-encoding: chunked", b"Content-Length: %d" % len(data), head, flags=re.I), data


# Each takes the complete head and body of a response and returns what to send instead.
FAULTS = {
    "none": lambda head, body: (head, body),  # the control: the proxy alone breaks nothing
    "status": _replace(rb"\AHTTP/1.1 400", b"HTTP/1.1 422"),
    "retry-after": _replace(rb"\r\nretry-after: \d+", b"\r\nRetry-After: 7"),
    "disposition": _replace(rb"\r\ncontent-disposition: [^\r]*", b""),
    "challenge": _replace(rb"\r\nwww-authenticate: [^\r]*", b""),
    "allow": _replace(rb"\r\nallow: [^\r]*", b""),
    "problem-type": _replace(rb"application/problem\+json", b"application/json"),
    "truncate": lambda head, body: (head, body[:-6] if b"application/pdf" in head else body),
    "buffer": lambda head, body: _dechunk(head, body) if b"application/pdf" in head else (head, body),
    "kind": lambda head, body: (head, body.replace(b'"InvalidRequest"', b'"invalidRequest"')),
    "trace": lambda head, body: (head, body.replace(b'"traceId":"00-', b'"traceId":"01-')),
    "health": lambda head, body: (head, body.replace(b'{"status":"Healthy"', b'{"status":"healthy"')),
}


class Proxy:
    def __init__(self, upstream, edit_request, edit_response):
        self.upstream = upstream
        self.edit_request = edit_request
        self.edit_response = edit_response
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.address = self.listener.getsockname()
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self):
        self.listener.close()

    def _accept(self):
        while True:
            try:
                client, _ = self.listener.accept()
            except OSError:
                return
            threading.Thread(target=self._relay, args=(client,), daemon=True).start()

    def _relay(self, client):
        try:
            server = socket.create_connection(self.upstream)
        except OSError:
            client.close()
            return

        def requests():
            try:
                while data := client.recv(65536):
                    server.sendall(self.edit_request(data))
                server.shutdown(socket.SHUT_WR)
            except OSError:
                pass
            finally:
                # A client that is gone must look gone to the server as well.
                try:
                    server.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

        threading.Thread(target=requests, daemon=True).start()
        received = b""
        try:
            while data := server.recv(262144):
                received += data
                if self.edit_response is None:
                    client.sendall(received)
                    received = b""
                elif self._complete(received):
                    break
            if b"\r\n\r\n" in received:
                head, body = received.split(b"\r\n\r\n", 1)
                head, body = self.edit_response(head, body)
                received = head + b"\r\n\r\n" + body
            client.sendall(received)
        except OSError:
            pass
        finally:
            client.close()
            server.close()

    @staticmethod
    def _complete(received):
        if b"\r\n\r\n" not in received:
            return False
        head, body = received.split(b"\r\n\r\n", 1)
        if length := re.search(rb"\r\ncontent-length: (\d+)", head, re.I):
            return len(body) >= int(length[1])
        return body.endswith(b"0\r\n\r\n")


def injector(fault, rewrite=None):
    """A function that puts the fault, or a change to the requests, in front of a server's address."""
    # The replacement keeps the length, which the request has already told: an option under another
    # name is an unknown member, which the server ignores, as if it did not implement the option.
    old, new = rewrite.encode().split(b"=>") if rewrite else (b"", b"")
    if len(old) != len(new):
        raise SystemExit("--rewrite needs two texts of the same length")
    edit = (lambda data: data.replace(old, new)) if old else (lambda data: data)
    return lambda address: Proxy(address, edit, FAULTS[fault] if fault else None)
