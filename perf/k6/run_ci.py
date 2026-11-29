"""Run k6 against the hosted Compose stack with an ephemeral JWKS identity."""

import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
import time
from uuid import uuid4


def b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=")


def fixture_identity(issuer, audience):
    kid = str(uuid4())
    claims = {
        "iss": issuer, "aud": audience, "sub": str(uuid4()),
        "role": "authenticated", "tenant_id": "k6-fixture",
        "iat": int(time.time()), "exp": int(time.time()) + 300,
    }
    signing_input = b".".join(
        b64url(json.dumps(part).encode())
        for part in ({"alg": "RS256", "kid": kid, "typ": "JWT"}, claims)
    )
    with TemporaryDirectory(prefix="forge-k6-key-") as directory:
        key = str(Path(directory) / "key.pem")
        subprocess.run(
            ["openssl", "genpkey", "-algorithm", "RSA",
             "-pkeyopt", "rsa_keygen_bits:2048", "-pkeyopt", "rsa_keygen_pubexp:65537",
             "-out", key],
            check=True, timeout=15, stderr=subprocess.PIPE,
        )
        modulus = subprocess.check_output(
            ["openssl", "rsa", "-in", key, "-modulus", "-noout"], timeout=5,
        ).strip().split(b"=", 1)[1]
        signature = subprocess.check_output(
            ["openssl", "dgst", "-sha256", "-sign", key], input=signing_input, timeout=5,
        )
    jwks = {"keys": [{
        "kty": "RSA", "kid": kid, "alg": "RS256", "use": "sig",
        "n": b64url(bytes.fromhex(modulus.decode())).decode(), "e": "AQAB",
    }]}
    return (signing_input + b"." + b64url(signature)).decode(), json.dumps(jwks).encode()


def main():
    host = subprocess.check_output(
        ["docker", "compose", "exec", "-T", "fdb-gateway",
         "getent", "ahostsv4", "host.docker.internal"],
        text=True, timeout=10,
    ).split()[0]
    token, jwks = fixture_identity(os.environ["FORGE_K6_ISSUER"], os.environ["FORGE_K6_AUDIENCE"])

    class PublicKeys(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/jwks.json":
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(jwks)))
            self.end_headers()
            self.wfile.write(jwks)

        def log_message(self, *_args):
            pass

    with ThreadingHTTPServer((host, int(os.environ["FORGE_K6_JWKS_PORT"])), PublicKeys) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            return subprocess.run(
                ["k6", "run", "perf/k6/regression.js"],
                env=dict(os.environ, BASE_URL="http://127.0.0.1:8080", TOKEN=token),
                timeout=90,
            ).returncode
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    raise SystemExit(main())
