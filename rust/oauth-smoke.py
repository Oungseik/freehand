"""Offline ChatGPT plan flow using Python and the OpenSSL CLI. Run python3 rust/oauth-smoke.py target/debug/freehand."""

import base64
import hashlib
import http.client
import json
import os
import runpy
import secrets
import select
import stat
import struct
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import parse_qsl, urlencode, urlsplit


def encode(data):
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_body(self, data, status=200):
        body = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        srv = self.server
        if self.path == "/v1/responses":
            self.websocket()
        elif self.path == "/v1/models":
            assert self.headers["Authorization"] == "Bearer " + srv.access
            self.send_body({"models": [
                {"slug": "hidden-model", "visibility": "hide"},
                {"slug": "plan-model", "visibility": "list", "display_name": "ChatGPT fixture"},
            ]})
        elif self.path == "/.well-known/jwks.json":
            self.send_body({"keys": [srv.public]})
        else:
            assert self.path == "/.well-known/openid-configuration"
            self.send_body({"issuer": srv.base, "jwks_uri": srv.base + "/.well-known/jwks.json",
                            "revocation_endpoint": srv.base + "/oauth/revoke"})

    def websocket(self):
        # This fixture only handles the small, unfragmented text frames in the scenario.
        srv = self.server
        assert self.headers["Authorization"] == "Bearer " + srv.access
        assert self.headers["Upgrade"].lower() == "websocket"
        self.protocol_version = "HTTP/1.1"
        self.close_connection = True
        if srv.reject_once:
            srv.reject_once = False
            self.send_body({"error": {"message": "Expired"}}, status=401)
            return
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        accept = base64.b64encode(hashlib.sha1(key.encode()).digest()).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        last_id = None
        while True:
            head = self.rfile.read(2)
            if not head or head[0] == 0x88:
                return
            assert head[0] == 0x81 and head[1] & 0x80
            size = head[1] & 127
            if size == 126:
                size = int.from_bytes(self.rfile.read(2), "big")
            elif size == 127:
                size = int.from_bytes(self.rfile.read(8), "big")
            assert size < 1_000_000
            mask = self.rfile.read(4)
            body = json.loads(bytes(v ^ mask[i % 4] for i, v in enumerate(self.rfile.read(size))))
            assert body.get("previous_response_id") == last_id
            last_id = self.inference(body)

    def inference(self, body):
        srv = self.server
        assert body["type"] == "response.create" and body["store"] is False
        assert "max_output_tokens" not in body and "stream" not in body
        assert body["model"] == "plan-model"
        if body["tools"]:
            tools = body["tools"][0]
            assert tools["type"] == "namespace" and tools["name"] == "freehand"
            assert tools["tools"][0]["name"] == "bash"
            if srv.interactive:
                srv.chat.append(body)
            else:
                srv.requests.append(body)
        events = []
        if len(srv.requests) == 1:
            items = [
                {"type": "reasoning", "id": "r", "encrypted_content": "opaque", "summary": []},
                {"type": "function_call", "id": "fc", "namespace": "freehand", "name": "bash",
                 "call_id": "demo", "arguments": json.dumps({"command": "printf fixture-result",
                                                            "description": "Test Bash"})},
            ]
        else:
            if srv.interactive:
                text = ["Acknowledged", "Continued"][len(srv.chat) - 1]
            else:
                text = ["OK", "", "Completed", "Resumed"][len(srv.requests)]
            events.append({"type": "response.output_text.delta", "delta": text})
            items = [{"type": "message", "role": "assistant", "id": "msg", "phase": "final_answer",
                      "content": [{"type": "output_text", "text": text}]}]
        for index, item in enumerate(items):
            events.append({"type": "response.output_item.done", "item": item, "output_index": index})
        response_id = "resp_" + secrets.token_hex(6)
        events.append({"type": "response.completed", "response": {
            "id": response_id, "output": items, "status": "completed",
            "usage": {"input_tokens": 500, "output_tokens": 10}}})
        for event in events:
            data = json.dumps(event).encode()
            size = len(data)
            header = bytes([0x81, size]) if size < 126 else struct.pack("!BBH", 0x81, 126, size)
            self.wfile.write(header + data)
        return response_id

    def do_POST(self):
        srv = self.server
        data = self.rfile.read(int(self.headers["Content-Length"]))
        assert self.path != "/v1/responses", "Inference must use WebSockets"
        form = dict(parse_qsl(data.decode()))
        assert form["client_id"] == srv.client_id
        if self.path == "/oauth/revoke":
            assert form["token_type_hint"] == "refresh_token" and form["token"] == srv.refresh
            srv.revoked = True
            self.send_body({})
            return
        assert self.path == "/api/accounts/oauth/token"
        assert form["resource"] == "https://api.openai.com/v1"
        result = {}
        if form["grant_type"] == "refresh_token":
            assert form["refresh_token"] == srv.refresh
            srv.rotations += 1
        else:
            assert form["grant_type"] == "authorization_code" and form["code"] == srv.code
            assert form["redirect_uri"] == srv.params["redirect_uri"]
            assert encode(hashlib.sha256(form["code_verifier"].encode()).digest()) == srv.params["code_challenge"]
            claims = dict(iss=srv.base, sub="tester", aud=srv.client_id, nonce=srv.params["nonce"],
                          exp=int(time.time()) + 3600)
            if srv.fault in ("iss", "aud", "nonce"):
                claims[srv.fault] = "other"
            if srv.fault == "exp":
                claims["exp"] = 1
            header = encode(json.dumps({"alg": "RS256", "kid": "test"}).encode())
            message = header + "." + encode(json.dumps(claims).encode())
            signature = subprocess.check_output(
                ["openssl", "dgst", "-sha256", "-sign", srv.signing_key], input=message.encode())
            if srv.fault == "signature":
                signature = bytes([signature[0] ^ 1]) + signature[1:]
            result["id_token"] = message + "." + encode(signature)
            result["scope"] = srv.params["scope"]
        srv.access, srv.refresh = secrets.token_urlsafe(), secrets.token_urlsafe()
        srv.secrets.extend([srv.access, srv.refresh])
        self.send_body(dict(result, access_token=srv.access, refresh_token=srv.refresh, expires_in=3600))


def login(server, binary, env, *, first, fault=None):
    server.fault = fault
    command = [binary, "login", "--no-browser", "--port", "0"]
    with subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0) as child:
        try:
            assert select.select([child.stdout], [], [], 8)[0], "No browser sign-in prompt"
            assert b"Continue with ChatGPT" in child.stdout.readline()
            url = urlsplit(child.stdout.readline().strip().decode())
            assert url.path == "/api/accounts/authorize" and url.netloc == urlsplit(server.base).netloc
            p = server.params = dict(parse_qsl(url.query))
            assert p["client_id"] == ("dynamic_agent_client" if first else server.client_id)
            assert ("agent_name_hint" in p) == first
            assert p["ext_agent_host_id"].startswith("urn:uuid:")
            assert p["code_challenge_method"] == "S256" and len(p["code_challenge"]) == 43
            assert "chatgpt.tokens.use.direct" in p["scope"].split()
            server.code = secrets.token_urlsafe()
            cb = urlsplit(p["redirect_uri"])
            assert cb.scheme == "http" and cb.hostname == "127.0.0.1" and cb.path == "/auth/callback"
            for state, expected in [("wrong-state", 400), (p["state"], 200)]:
                query = {"code": server.code, "state": state}
                if first:
                    query["client_id"] = server.client_id
                conn = http.client.HTTPConnection(cb.hostname, cb.port, timeout=5)
                conn.request("GET", cb.path + "?" + urlencode(query))
                assert conn.getresponse().status == expected
                conn.close()
            out, err = child.communicate(timeout=8)
            assert all(value.encode() not in out + err for value in (server.code, server.access, server.refresh))
            if fault:
                assert child.returncode and b"ID token" in err, err
            else:
                assert child.returncode == 0 and b"Signed in with ChatGPT as tester" in out, err
        finally:
            if child.poll() is None:
                child.kill()


def picker(binary, project, env):
    terminal = runpy.run_path(str(Path(__file__).with_name("pty-smoke.py")))
    expect = terminal["expect"]
    master, slave = os.openpty()
    try:
        terminal["resize"](slave, 115, 32)
        with subprocess.Popen([binary], cwd=project, env=dict(env, TERM="xterm-256color"),
                              stdin=slave, stdout=slave, stderr=slave, start_new_session=True) as child:
            try:
                expect(master, b"Trust this folder?")
                os.write(master, b"n")
                expect(master, b"plan-model", b"ChatGPT plan")
                os.write(master, b"/model\r")
                expect(master, b"ChatGPT fixture")
                os.write(master, b"\r")
                expect(master, b"plan-model")
                os.write(master, b"First user turn\r")
                expect(master, b"Acknowledged", b"Ask anything")
                os.write(master, b"Next user turn\r")
                expect(master, b"Continued", b"Ask anything")
                os.write(master, b"\x04\x04")
                assert child.wait(timeout=5) == 0
            finally:
                if child.poll() is None:
                    child.kill()
    finally:
        os.close(master)
        os.close(slave)


def exercise(binary, server, home):
    server.base = f"http://127.0.0.1:{server.server_port}"
    server.client_id = "issued_" + secrets.token_urlsafe()
    server.revoked = False
    server.requests, server.secrets = [], []
    server.interactive, server.chat = False, []
    server.reject_once, server.rotations = False, 0
    project = home / "project"
    project.mkdir()
    server.signing_key = home / "temporary-signing-key.pem"
    subprocess.run(["openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048",
                    "-out", server.signing_key], check=True, stderr=subprocess.DEVNULL)
    modulus = subprocess.check_output(["openssl", "rsa", "-in", server.signing_key, "-noout", "-modulus"])
    server.public = {"kty": "RSA", "kid": "test", "alg": "RS256", "use": "sig",
                     "n": encode(bytes.fromhex(modulus.decode().strip().split("=")[1])), "e": "AQAB"}
    env = dict(HOME=str(home), FREEHAND_HOME=str(home), PATH=os.environ["PATH"], FREEHAND_AUTH_BASE=server.base)
    path = home / "auth.json"
    env["OPENAI_API_KEY"] = "must-never-be-used"
    for fault in ("nonce", "iss", "aud", "exp", "signature"):
        login(server, binary, env, first=True, fault=fault)
        assert not path.exists(), "Saved an unverified identity"
    login(server, binary, env, first=True)
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    host = server.params["ext_agent_host_id"]
    data = json.loads(path.read_text())
    assert data["active"] == "tester" and data["accounts"]["tester"]["plan_usage"]
    status = subprocess.check_output([binary, "status"], env=env, timeout=8)
    assert b"Using ChatGPT plan" in status
    assert server.access.encode() not in status and server.refresh.encode() not in status

    def run(*args, success=True):
        child = subprocess.run([binary, *args], cwd=project, env=env, timeout=10, capture_output=True)
        assert all(s.encode() not in child.stdout + child.stderr for s in server.secrets)
        assert (child.returncode == 0) == success, child.stderr
        return child

    config = json.loads((home / "config.json").read_text())
    assert config["auth"] == "chatgpt" and config["model"] == "plan-model"
    assert run("models").stdout.strip() == b"plan-model"
    assert run("check").stdout.strip().endswith(b"OK")
    server.interactive = True
    picker(binary, project, env)
    server.interactive = False
    first, second = server.chat
    assert "previous_response_id" not in first and "previous_response_id" in second
    assert "First user turn" in str(first["input"])
    assert "Next user turn" in str(second["input"]) and "First user turn" not in str(second["input"])
    server.reject_once = True
    result = run("-p", "Test tool handling")
    assert result.stdout.strip() == b"Completed" and b"ChatGPT plan" in result.stderr
    assert server.rotations == 1 and len(server.requests) == 2, (server.rotations, len(server.requests))
    items = server.requests[-1]["input"]
    assert "previous_response_id" in server.requests[-1]
    assert items[0]["type"] == "function_call_output" and "opaque" not in str(items)
    assert any(i.get("call_id") == "demo" and "fixture-result" in i.get("output", "") for i in items)
    assert all("id" not in i for i in items)
    assert run("-c", "-p", "Follow up").stdout.strip() == b"Resumed"
    assert "previous_response_id" not in server.requests[-1]
    replay = server.requests[-1]["input"]
    assert any(i.get("encrypted_content") == "opaque" for i in replay)
    assert any(i.get("phase") == "final_answer" for i in replay)
    assert any(i.get("namespace") == "freehand" and i.get("call_id") == "demo" for i in replay)
    assert all("id" not in i for i in replay)
    assert len(server.requests) == 3
    for directory in ("trace", "sessions"):
        for f in (home / directory).rglob("*"):
            if f.is_file():
                data = f.read_bytes()
                assert all(s.encode() not in data for s in server.secrets)
    subprocess.run([binary, "logout"], env=env, check=True, timeout=8, capture_output=True)
    assert server.revoked
    assert b"fallback is disabled" in run("status", success=False).stdout
    assert b"freehand login" in run("-c", "-p", "No key fallback", success=False).stderr
    assert b"freehand login" in run("-p", "No key fallback", success=False).stderr
    account = json.loads(path.read_text())["accounts"]["tester"]
    assert account["client_id"] == server.client_id
    assert not {"refresh_token", "access_token", "id_token", "expires_at"}.intersection(account)
    login(server, binary, env, first=False)
    assert host == server.params["ext_agent_host_id"]


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve(strict=True)
    with TemporaryDirectory() as temp, ThreadingHTTPServer(("127.0.0.1", 0), Handler) as fake:
        threading.Thread(target=fake.serve_forever, daemon=True).start()
        try:
            exercise(executable, fake, Path(temp))
        finally:
            fake.shutdown()
    print("Offline ChatGPT sign-in, Ratatui model picker, WebSocket continuation, Bash, refresh, resume and logout passed.")
