#!/usr/bin/env python3
"""Disposable loopback HTTPS fixture for the Linux native-TLS regression.

Generates short-lived synthetic roots and leaves under TemporaryDirectory,
runs three single-accept 127.0.0.1:0 roles plus the isolated Rust child test,
checks server observations, and removes the temporary directory before it
prints the final success marker. No certificate, key or credential is printed.
"""

import base64
import hashlib
import os
from pathlib import Path
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
from urllib.parse import parse_qsl, urlsplit

SOCKET_TIMEOUT = 5.0
OPENSSL_TIMEOUT = 10.0
ACCEPT_TIMEOUT = 15.0
CHILD_TIMEOUT = 15.0
BASE_PATH = "/nextcloud"
ROOM_REQUEST_PATH = BASE_PATH + "/ocs/v2.php/apps/spreed/api/v4/room"
CHILD_TEST = "native_tls_child"
SUCCESS_MARKER = "https-fixture: ok"
EXPECTED_AUTHORIZATION = "Basic " + base64.b64encode(b"fixture-user:fixture-pass").decode("ascii")


class FixtureError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise FixtureError(message)


def run_openssl(*args):
    try:
        result = subprocess.run(
            ["openssl", *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=OPENSSL_TIMEOUT,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise FixtureError("openssl timed out")
    except OSError:
        raise FixtureError("openssl unavailable")
    if result.returncode != 0:
        raise FixtureError("certificate generation failed")


def make_ca(root, name):
    key, cert = root / f"{name}.key", root / f"{name}.pem"
    run_openssl(
        "req", "-x509", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(key), "-out", str(cert), "-days", "1", "-sha256",
        "-subj", f"/CN=talk-https-fixture-{name}",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign",
    )
    os.chmod(key, 0o600)
    return key, cert


def make_server_cert(root, name, ca_key, ca_cert, serial, common_name, san):
    key, csr, cert = root / f"{name}.key", root / f"{name}.csr", root / f"{name}.pem"
    extensions = root / f"{name}.ext"
    extensions.write_text(
        "[server_cert]\n"
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\n"
        f"subjectAltName={san}\n",
        encoding="ascii",
    )
    run_openssl(
        "req", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(key), "-out", str(csr), "-subj", f"/CN={common_name}",
    )
    run_openssl(
        "x509", "-req", "-in", str(csr),
        "-CA", str(ca_cert), "-CAkey", str(ca_key),
        "-set_serial", str(serial), "-out", str(cert),
        "-days", "1", "-sha256",
        "-extfile", str(extensions), "-extensions", "server_cert",
    )
    os.chmod(key, 0o600)
    return key, cert


def start_listener():
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    port = listener.getsockname()[1]
    require(0 < port <= 65535, "invalid listener port")
    return listener, port


def read_http(tls, observation):
    data = b""
    while b"\r\n\r\n" not in data and len(data) <= 65536:
        chunk = tls.recv(4096)
        if not chunk:
            return None
        data += chunk
    lines = data.partition(b"\r\n\r\n")[0].decode("latin-1").split("\r\n")
    parts = lines[0].split(" ") if lines else []
    if len(parts) < 2:
        return None
    headers = {}
    for line in lines[1:]:
        name, separator, value = line.partition(":")
        if separator:
            headers[name.strip().lower()] = value.strip()
    request = {
        "method": parts[0],
        "target": parts[1],
        "authorization_exact": headers.get("authorization") == EXPECTED_AUTHORIZATION,
        "ocs_api_request": headers.get("ocs-apirequest") == "true",
    }
    if "sec-websocket-key" in headers:
        require("authorization" not in headers, "unexpected upgrade credentials")
        request["key"] = headers["sec-websocket-key"]
    observation["http"].append(request)
    return request


def expected_request(request):
    target = request.get("target")
    if not isinstance(target, str):
        return False
    parsed = urlsplit(target)
    query = parse_qsl(parsed.query, keep_blank_values=True)
    format_values = [value for key, value in query if key == "format"]
    return (
        request.get("method") == "GET"
        and parsed.scheme == ""
        and parsed.netloc == ""
        and parsed.path == ROOM_REQUEST_PATH
        and parsed.fragment == ""
        and format_values == ["json"]
        and request.get("authorization_exact") is True
        and request.get("ocs_api_request") is True
    )


def upgrade(tls, request):
    require(request["target"] == BASE_PATH + "/push", "bad upgrade path")
    digest = hashlib.sha1((request["key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
    tls.sendall(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
                b"Sec-WebSocket-Accept: " + base64.b64encode(digest) + b"\r\n\r\n")
    with tls.makefile("rb") as reader:
        for value in (b"fixture-user", b"fixture-pass"):
            require(reader.read(2) == bytes([129, 128 + len(value)]), "expected masked text")
            mask, data = reader.read(4), reader.read(len(value))
            require(bytes(v ^ mask[i % 4] for i, v in enumerate(data)) == value, "bad authentication")
        tls.sendall(b"\x81\x0dauthenticated\x88\x00")
        reader.read(2)


def serve_once(listener, context, role, records, push):
    observation = {
        "accepted": False,
        "handshake_attempt": False,
        "handshake_ok": False,
        "handshake_failed": False,
        "plaintext_http": False,
        "http": [],
        "error": False,
    }
    records[role] = observation
    connection = tls = None
    try:
        listener.settimeout(ACCEPT_TIMEOUT)
        try:
            connection, _ = listener.accept()
        except OSError:
            return
        observation["accepted"] = True
        connection.settimeout(SOCKET_TIMEOUT)
        try:
            first = connection.recv(1, socket.MSG_PEEK)
        except OSError:
            first = b""
        if first == b"\x16":
            observation["handshake_attempt"] = True
        elif first:
            observation["plaintext_http"] = True
            return
        else:
            return
        try:
            tls = context.wrap_socket(connection, server_side=True)
            observation["handshake_ok"] = True
        except ssl.SSLEOFError:
            return
        except ssl.SSLError as error:
            text = str(error).lower()
            observation["handshake_failed"] = (
                "alert" in text
                and any(
                    token in text
                    for token in (
                        "unknown ca",
                        "certificate unknown",
                        "bad certificate",
                        "unknown_ca",
                        "certificate_unknown",
                        "bad_certificate",
                    )
                )
            )
            return
        except OSError:
            return
        if role != "valid":
            return
        try:
            request = read_http(tls, observation)
        except (OSError, ssl.SSLError):
            return
        if request is None:
            return
        if push:
            upgrade(tls, request)
            return
        if expected_request(request):
            body = b'{"ocs":{"meta":{"status":"ok","statuscode":100,"message":"OK"},"data":[]}}'
            status, content_type = "200 OK", "application/json"
        else:
            body, status, content_type = b"", "404 Not Found", "text/plain"
        response = (
            f"HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n"
            f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n"
        ).encode("ascii") + body
        try:
            tls.sendall(response)
        except OSError:
            pass
    except BaseException:
        observation["error"] = True
        raise
    finally:
        if tls is not None:
            try:
                tls.close()
            except OSError:
                pass
        elif connection is not None:
            try:
                connection.close()
            except OSError:
                pass


def child_env(trust_file, trust_dir, scenario, ports):
    env = os.environ.copy()
    env.pop("SSL_CERT_FILE", None)
    env.pop("SSL_CERT_DIR", None)
    env.update(
        SSL_CERT_FILE=str(trust_file),
        SSL_CERT_DIR=str(trust_dir),
        TALK_HTTPS_SCENARIO=scenario,
        TALK_HTTPS_VALID_PORT=str(ports["valid"]),
        TALK_HTTPS_WRONG_SAN_PORT=str(ports["wrong_san"]),
        TALK_HTTPS_UNKNOWN_CA_PORT=str(ports["unknown_ca"]),
    )
    return env


def run_child(executable, env):
    try:
        result = subprocess.run(
            [str(executable), "--exact", CHILD_TEST, "--ignored", "--test-threads=1"],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=CHILD_TIMEOUT,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise FixtureError("child test timed out")
    except (OSError, ValueError):
        raise FixtureError("child test could not start")
    require(result.returncode == 0, "child test failed")
    lines = [line.strip() for line in result.stdout.splitlines()]
    require(f"test {CHILD_TEST} ... ok" in lines, "child test missing exact ok")
    require(
        any(line.startswith("test result: ok. 1 passed; 0 failed;") for line in lines),
        "child test did not report exactly one passed",
    )


def verify(records, push):
    valid = records.get("valid", {})
    require(valid.get("error") is False, "valid handler error")
    require(valid.get("accepted") is True, "valid server did not accept")
    require(
        valid.get("handshake_attempt") is True
        and valid.get("handshake_ok") is True
        and valid.get("handshake_failed") is False,
        "valid server handshake invalid",
    )
    require(valid.get("plaintext_http") is False, "valid server saw plaintext HTTP")
    requests = valid.get("http", [])
    require(len(requests) == 1, "valid server expected one request")
    if push:
        require("key" in requests[0], "expected websocket upgrade")
    else:
        require(expected_request(requests[0]), "valid request invalid")
    for role in ("wrong_san", "unknown_ca"):
        observation = records.get(role, {})
        require(observation.get("error") is False, "negative handler error")
        require(observation.get("accepted") is True, "negative server did not accept")
        require(
            observation.get("handshake_attempt") is True
            and observation.get("handshake_failed") is True
            and observation.get("handshake_ok") is False,
            "negative server did not observe failed handshake",
        )
        # Primary negative evidence is the TLS alert and incomplete handshake
        # above; an empty HTTP list alone would be vacuous after handshake failure.
        require(
            observation.get("plaintext_http") is False
            and observation.get("http") == [],
            "negative server received HTTP bytes",
        )


def run_fixture(executable):
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="talk-https-fixture-") as temp:
        root = Path(temp)
        ca_key, ca_cert = make_ca(root, "ca")
        _, other_ca_cert = make_ca(root, "other-root")
        valid_key, valid_cert = make_server_cert(
            root, "valid", ca_key, ca_cert, 1, "127.0.0.1", "IP:127.0.0.1"
        )
        wrong_key, wrong_cert = make_server_cert(
            root, "wrong-san", ca_key, ca_cert, 2, "wrong.invalid", "DNS:wrong.invalid"
        )
        trust_dir = root / "trust-dir"
        trust_dir.mkdir(mode=0o700)

        for push in (False, True):
            listeners, threads, ports, records = [], [], {}, {}
            try:
                for role, cert, key in (
                    ("valid", valid_cert, valid_key),
                    ("wrong_san", wrong_cert, wrong_key),
                    ("unknown_ca", valid_cert, valid_key),
                ):
                    listener, port = start_listener()
                    listeners.append(listener)
                    ports[role] = port
                    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
                    context.load_cert_chain(certfile=str(cert), keyfile=str(key))
                    thread = threading.Thread(
                        target=serve_once,
                        args=(listener, context, role, records, push),
                        daemon=True,
                    )
                    thread.start()
                    threads.append(thread)

                run_child(executable, child_env(ca_cert, trust_dir, "push-trusted" if push else "trusted", ports))
                run_child(executable, child_env(other_ca_cert, trust_dir, "push-unknown-ca" if push else "unknown-ca", ports))
                for thread in threads:
                    thread.join(timeout=ACCEPT_TIMEOUT)
                    require(not thread.is_alive(), "fixture handler did not finish")
            finally:
                for listener in listeners:
                    try:
                        listener.close()
                    except OSError:
                        pass
            verify(records, push)


def main():
    if len(sys.argv) != 2 or not sys.argv[1]:
        print("https-fixture: invalid arguments", file=sys.stderr)
        return 2
    try:
        run_fixture(sys.argv[1])
    except FixtureError as error:
        print(f"https-fixture: {error}", file=sys.stderr)
        return 1
    except (OSError, ssl.SSLError, subprocess.SubprocessError):
        print("https-fixture: fixture environment error", file=sys.stderr)
        return 1
    print(SUCCESS_MARKER, flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
