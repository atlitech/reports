"""A small token issuer: OpenID discovery and signing keys over HTTPS, and tokens signed by openssl."""

import base64
import hashlib
import hmac
import http.server
import json
import pathlib
import shutil
import ssl
import subprocess
import tempfile
import threading
import time

from .server import RUN, Target, bind_address


def openssl(*arguments, data=None):
    return subprocess.run(["openssl", *map(str, arguments)], input=data, capture_output=True, check=True).stdout


def base64url(data):
    if not isinstance(data, bytes):
        data = json.dumps(data, separators=(",", ":")).encode()
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


class SigningKey:
    def __init__(self, path):
        self.path = path
        openssl("genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", path)
        modulus = bytes.fromhex(openssl("rsa", "-in", path, "-noout", "-modulus").decode().split("=")[1].strip())
        self.id = hashlib.sha256(modulus).hexdigest()[:16]
        self.public = {"kty": "RSA", "use": "sig", "alg": "RS256", "kid": self.id, "n": base64url(modulus), "e": "AQAB"}

    def sign(self, claims, header=None):
        unsigned = ".".join(map(base64url, ({"alg": "RS256", "typ": "JWT", "kid": self.id, **(header or {})}, claims)))
        return unsigned + "." + base64url(openssl("dgst", "-sha256", "-sign", self.path, data=unsigned.encode()))


class Issuer:
    AUDIENCE = "reports-api"

    def __init__(self):
        self.directory = pathlib.Path(tempfile.mkdtemp(prefix=RUN + "-issuer-"))
        self._make_certificates()
        self.key, self.second_key, self.foreign_key = (
            SigningKey(self.directory / f"signing-{n}.pem") for n in range(3)
        )
        issuer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                documents = {
                    "/.well-known/openid-configuration": {"issuer": issuer.url, "jwks_uri": issuer.url + "/keys"},
                    "/keys": {"keys": [issuer.key.public, issuer.second_key.public]},
                }
                body = json.dumps(documents.get(self.path, {})).encode()
                self.send_response(200 if self.path in documents else 404)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        self._server = http.server.ThreadingHTTPServer((bind_address(), 0), Handler)
        self._server.daemon_threads = True
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(self.directory / "tls.pem", self.directory / "tls.key")
        self._server.socket = context.wrap_socket(self._server.socket, server_side=True)
        threading.Thread(target=self._server.serve_forever, args=(0.05,), daemon=True).start()
        self.url = f"https://{Target.host()}:{self._server.server_port}"

    def _make_certificates(self):
        ca, tls = self.directory / "ca", self.directory / "tls"
        openssl(
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", 2, "-subj", "/CN=Conformance test CA",
            "-keyout", f"{ca}.key", "-out", f"{ca}.pem", "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        )
        openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=issuer", "-keyout", f"{tls}.key", "-out", f"{tls}.csr")
        extensions = self.directory / "tls.cnf"
        extensions.write_text(
            "subjectAltName=DNS:host.docker.internal,DNS:localhost,IP:127.0.0.1\n"
            "basicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n"
            "keyUsage=critical,digitalSignature,keyEncipherment\n"
        )
        openssl(
            "x509", "-req", "-in", f"{tls}.csr", "-CA", f"{ca}.pem", "-CAkey", f"{ca}.key", "-CAcreateserial",
            "-days", 2, "-out", f"{tls}.pem", "-extfile", extensions,
        )
        self.authority_file = pathlib.Path(f"{ca}.pem")
        self.authority_file.chmod(0o644)

    def env(self):
        """The settings that make a server trust this issuer; mount `mounts()` with them."""
        prefix = "ReportsServer__Authentication__"
        return {
            prefix + "Mode": "JwtBearer", prefix + "Jwt__Authority": self.url, prefix + "Jwt__Audience": self.AUDIENCE,
            "SSL_CERT_FILE": "/issuer-ca.pem" if Target.in_docker() else str(self.authority_file),
        }

    def mounts(self):
        return [(self.authority_file, "/issuer-ca.pem,readonly")] if Target.in_docker() else []

    def claims(self, **changes):
        now = int(time.time())
        claims = {
            "iss": self.url, "aud": self.AUDIENCE, "sub": "app", "iat": now - 5, "nbf": now - 5, "exp": now + 600,
            "roles": ["reports.convert"], **changes,
        }
        return {name: value for name, value in claims.items() if value is not None}

    def token(self, key=None, header=None, **changes):
        return (key or self.key).sign(self.claims(**changes), header)

    def unsigned_token(self):
        return base64url({"alg": "none", "typ": "JWT"}) + "." + base64url(self.claims()) + "."

    def token_signed_with_the_public_key(self):
        """An HS256 token whose secret is the RSA public key, which a careless validator accepts."""
        public = openssl("rsa", "-in", self.key.path, "-pubout")
        unsigned = base64url({"alg": "HS256", "typ": "JWT", "kid": self.key.id}) + "." + base64url(self.claims())
        return unsigned + "." + base64url(hmac.digest(public, unsigned.encode(), "sha256"))

    def close(self):
        self._server.shutdown()
        self._server.server_close()
        shutil.rmtree(self.directory, ignore_errors=True)
