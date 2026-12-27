"""Synthetic, single-user Talk server for the two isolated package smokes."""
import base64
import datetime
import json
import os
import runpy
import secrets
import socket
import ssl
import tempfile
import threading
import time
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

assert os.environ["HOME"].startswith(("/tmp/talk-offscreen.", "/tmp/talk-private-bus."))
BASE = "http://127.0.0.1:17891"
PASSWORD = secrets.token_urlsafe(27)
AUTH = "Basic " + base64.b64encode(("alice:" + PASSWORD).encode()).decode()
FEATURES = [
    "chat-v2", "conversation-v4", "chat-permission", "chat-read-marker",
    "chat-read-status", "chat-reference-id", "favorites", "voice-message-sharing",
]


def row(number, text, sender="bob"):
    return dict(id=number, token="qa", conversationToken="qa", timestamp=int(time.time()),
                actorType="users", actorId=sender, actorDisplayName=sender.title(),
                message=text, messageType="comment", isReplyable=True)


rows = [row(1, "Test room"), row(2, "Are you there?")]
opened = threading.Event()
changed = threading.Condition()
invites = []
invitation_id = 4
permissions = 255
flags = 0
VIDEO = "/remote.php/dav/files/alice/Talk/test.MP4"


def room():
    return dict(type=2, id=5, token="qa", displayName="Planning", participantType=2,
                permissions=permissions, lastReadMessage=1, lastMessage=rows[-1], unreadMessages=1,
                lastActivity=rows[-1]["timestamp"], isSensitive=False, readOnly=0, notificationLevel=1,
                hasCall=bool(invites or flags), canStartCall=True,
                sessionId="local", participantFlags=flags)


def mark(event):
    # Do not log request URLs, headers, contents or generated credentials.
    os.write(1, (event + "\n").encode("ascii"))


class Local(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, data, status=200, raw=False, **headers):
        if not raw:
            data = {"ocs": {"meta": {"status": "ok", "statuscode": 200}, "data": data}}
        payload = json.dumps(data).encode()
        self.respond(payload, status, "application/json", headers)

    def respond(self, payload, status, content_type, headers):
        self.send_response(status)
        for key, value in headers.items():
            self.send_header(key, value)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def authenticated(self):
        if self.headers.get("Authorization") == AUTH:
            return True
        mark("REJECTED")
        self.reply({}, 401)
        return False

    def do_PROPFIND(self):
        if not self.authenticated():
            return
        if self.path != VIDEO or self.headers.get("Depth") != "0":
            return self.reply({}, 404)
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        mark("verify-video")
        props = f"""<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
            <d:response><d:href>{VIDEO}</d:href><d:propstat><d:status>HTTP/1.1 200 OK</d:status>
            <d:prop><oc:fileid>42</oc:fileid><d:getetag>"revision"</d:getetag></d:prop>
            </d:propstat></d:response></d:multistatus>"""
        self.respond(props.encode(), 207, "application/xml", {})

    def do_GET(self):
        parsed = urlsplit(self.path)
        path = parsed.path
        if path == "/login/flow/1":
            mark("opener")
            if os.environ.get("TALK_SMOKE_PLATFORM") == "android":
                # Keep the browser on top until the test releases the grant.
                grant = Path(os.environ["TALK_SMOKE"]) / "grant"
                for _ in range(300):
                    if grant.exists():
                        break
                    time.sleep(.1)
                else:
                    mark("REJECTED")
                    return self.reply({}, 408)
            opened.set()
            return self.reply({})
        if not self.authenticated():
            return
        if path == VIDEO:
            if self.headers.get("If-Match") != '"revision"':
                mark("REJECTED")
                return self.reply({}, 412)
            mark("video")
            data = Path("target/cross-clips/test.MP4").read_bytes()
            return self.respond(data, 200, "video/mp4", {})
        if path.endswith("/capabilities"):
            mark("authenticated")
            config = {"call": {"enabled": True},
                      "chat": {"max-length": 4096, "attachments-folder": "Talk"}}
            return self.reply({"capabilities": {"spreed": {"features": FEATURES, "config": config}}})
        if path.endswith("/notifications"):
            if invites:
                mark("invited")
            return self.reply(invites)
        if path.endswith("/signaling/settings"):
            mark("call-settings")
            return self.reply(dict(signalingMode="internal", userId="alice", stunservers=[], turnservers=[]))
        if path.endswith("/signaling/qa"):
            time.sleep(.8)
            user = dict(sessionId="local", inCall=flags, displayName="Alice", participantPermissions=255)
            return self.reply([dict(type="usersInRoom", data=[user])])
        if path.endswith("/room/qa"):
            return self.reply(room())
        if path.endswith("/room"):
            if flags:
                mark("joined-room")
            if invites and not flags:
                mark("invited-room")
            if permissions != 255:
                mark("restricted")
            mark("rooms")
            return self.reply([room()])
        if path.endswith("/chat/qa"):
            query = parse_qs(parsed.query)
            if query.get("lookIntoFuture") == ["1"]:
                mark("poll")
                last = int(query.get("lastKnownMessageId", ["0"])[0])
                with changed:
                    if not changed.wait_for(lambda: len(rows) > last, timeout=20):
                        return self.reply([], 304)
                    data = rows[last:]
                time.sleep(.2)
                mark("echo")
            else:
                mark("history")
                data = list(rows)
            return self.reply(data, **{"X-Chat-Last-Given": str(data[-1]["id"])})
        self.reply([])

    def do_POST(self):
        global flags, permissions, invitation_id
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        path = urlsplit(self.path).path
        if path.endswith("/index.php/login/v2"):
            opened.clear()
            mark("start")
            return self.reply({"login": BASE + "/login/flow/1",
                               "poll": {"endpoint": BASE + "/poll", "token": "test-flow"}}, raw=True)
        if path == "/poll":
            if json.loads(body) != {"token": "test-flow"}:
                mark("REJECTED")
                return self.reply({}, 400, raw=True)
            if not opened.is_set():
                if os.environ.get("TALK_SMOKE_PLATFORM") == "android":
                    mark("unexpected-background-poll")
                return self.reply({}, 404, raw=True)
            opened.clear()
            mark("approved")
            return self.reply({"server": BASE, "loginName": "alice", "appPassword": PASSWORD}, raw=True)
        if path in ("/fixture/restrict", "/fixture/restore"):
            permissions = 255 & ~(16 | 32) if path.endswith("restrict") else 255
            return self.reply({})
        if path == "/fixture/ring":
            invitation_id += 1
            invites[:] = [dict(app="spreed", object_type="call", user="alice", shouldNotify=True,
                              actions=[dict(primary=True, link=BASE + "/call/qa#direct-call")],
                              object_id="qa", notification_id=invitation_id,
                              datetime=datetime.datetime.now(datetime.UTC).isoformat())]
            return self.reply({})
        if path == "/fixture/video":
            with changed:
                post = row(len(rows) + 1, "{file}")
                post["messageParameters"] = {"file": dict(type="file", id="42", name="test.MP4",
                                                          mimetype="video/mp4", path="Talk/test.MP4")}
                rows.append(post)
                changed.notify_all()
            return self.reply({})
        if path == "/fixture/message":
            with changed:
                rows.append(row(len(rows) + 1, "Another message"))
                changed.notify_all()
            return self.reply({})
        if not self.authenticated():
            return
        if path.endswith("/room/qa/participants/active"):
            mark("activate")
            return self.reply(room())
        if path.endswith("/call/qa"):
            flags = json.loads(body)["flags"]
            mark("join-" + str(flags))
            return self.reply({})
        if path.endswith("/shares"):
            mark("share" if b"qa" in body else "wrong-destination")
            return self.reply({"id": "1"})
        if path.endswith("/chat/qa"):
            draft = json.loads(body)
            with changed:
                msg = row(len(rows) + 1, draft["message"], "alice")
                mark("posted" if draft["message"] in ("abcdiHiLocal", "HiLocal") else "unexpected-text")
                if "referenceId" in draft:
                    msg["referenceId"] = draft["referenceId"]
                rows.extend([msg, row(len(rows) + 2, "Received!")])
                changed.notify_all()
            return self.reply(msg)
        self.reply([])

    def do_DELETE(self):
        global flags
        if not self.authenticated():
            return
        path = urlsplit(self.path).path
        if path.endswith("/call/qa"):
            flags = 0
            mark("leave")
        elif path.endswith("/participants/active"):
            mark("deactivate")
        elif path.endswith(f"/notifications/{invitation_id}"):
            invites.clear()
            mark("decline")
        self.reply({})

    def do_MKCOL(self):
        if self.authenticated():
            mark("folder")
            self.reply({}, 201)

    def do_PUT(self):
        if not self.authenticated():
            return
        data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        if self.path.endswith("/Talk/test.txt") and data == b"synthetic upload":
            mark("file")
        elif data.startswith(b"RIFF") and data[8:12] == b"WAVE" and len(data) > 44:
            mark("voice-wave")
        else:
            mark("unexpected-file")
        self.reply({}, 201)


def missing_issuer():
    # Send a leaf signed by an unknown issuer and omit the root. Wine 11.23
    # can accept this even when it rejects a complete untrusted chain.
    fixture = runpy.run_path("tests/native/https_fixture.py")
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        ca = fixture["make_ca"](folder, "unknown")
        key, cert = fixture["make_server_cert"](folder, "leaf", *ca, 1, "127.0.0.1", "IP:127.0.0.1")
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
    with socket.create_server(("127.0.0.1", 17892)) as listener:
        mark("waiting")
        connection, _ = listener.accept()
    with connection:
        connection.settimeout(5)
        if connection.recv(1, socket.MSG_PEEK) != b"\x16":
            return mark("unexpected-plaintext")
        try:
            with context.wrap_socket(connection, server_side=True) as tls:
                if tls.recv(1):
                    return mark("unexpected-untrusted-login")
        except (ConnectionResetError, ssl.SSLEOFError):
            pass
        except ssl.SSLError as error:
            if error.reason not in ("TLSV1_ALERT_UNKNOWN_CA", "SSLV3_ALERT_BAD_CERTIFICATE",
                                    "SSLV3_ALERT_CERTIFICATE_UNKNOWN"):
                raise
    mark("tls-rejected")


server = ThreadingHTTPServer(("127.0.0.1", 17891), Local)
threading.Thread(target=missing_issuer, daemon=True).start()
server.serve_forever()
