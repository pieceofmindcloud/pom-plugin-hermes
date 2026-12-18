"""Loopback bridge tests with a fake Hermes server; no upstream install or network."""
import http.client
import http.server
import importlib.util
from pathlib import Path
import os
import socket
import sys
import tempfile
import threading
import unittest

spec = importlib.util.spec_from_file_location("runtime", Path(__file__).resolve().parents[1] / "runtime.py")
runtime = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runtime)

class FakeHermes(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        chunks = []
        if self.headers.get("Transfer-Encoding") == "chunked":
            while True:
                size = int(self.rfile.readline().strip(), 16)
                if not size:
                    self.rfile.readline()
                    break
                chunks.append(self.rfile.read(size))
                self.rfile.read(2)
        else:
            chunks.append(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        data = b"".join(chunks)
        if self.path == "/webapp/window-session":
            data = b'{"token": "real-credential"}'
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/":
            content = b"<!doctype html><html><head><script>boot()</script></head><body></body></html>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Security-Policy", "default-src 'none'; script-src 'self' 'sha256-boot'; frame-ancestors 'none'")
            self.send_header("X-Seen-Accept-Encoding", self.headers.get("Accept-Encoding", ""))
        else:
            content = "|".join(self.headers.get(name, "") for name in
                               ("Host", "X-Forwarded-Prefix", "X-Hermes-Session-Token", "Authorization")).encode()
            self.send_response(200)
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)
    def log_message(self, *_args): pass

def json_loads(data):
    import json
    return json.loads(data)


class CredentialTests(unittest.TestCase):
    def test_each_launch_writes_a_fresh_user_only_token_the_gateway_accepts(self):
        with tempfile.TemporaryDirectory() as home:
            first = runtime.write_browser_token(home)
            second = runtime.write_browser_token(home)
            path = Path(home) / "webapp" / "session-token"
            self.assertNotEqual(first, second)
            self.assertEqual(path.read_text(), second + "\n")
            # gateway/webapp_listener._TOKEN_FORMAT; anything else is replaced by a token we do not know.
            self.assertRegex(second, r"^[A-Za-z0-9_-]{43}$")
            if os.name != "nt":
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
                self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)
            self.assertEqual(os.listdir(path.parent), ["session-token"])

    def test_each_profile_gets_the_launch_key_unless_its_owner_set_one(self):
        with tempfile.TemporaryDirectory() as home:
            profiles = Path(home) / "profiles"
            for name in ("llama-cpp", "mine", ".staging-x", "noconfig"):
                (profiles / name).mkdir(parents=True)
            for name in ("llama-cpp", "mine", ".staging-x"):
                (profiles / name / "config.yaml").write_text("{}\n")
            (profiles / "llama-cpp" / ".env").write_text("OTHER=keep\n")
            (profiles / "mine" / ".env").write_text("API_SERVER_KEY=owner-key\n")
            keys = runtime.profile_api_keys(home, "launch-1")
            self.assertEqual(keys, {"llama-cpp": "launch-1", "mine": "owner-key"})
            env = (profiles / "llama-cpp" / ".env").read_text()
            self.assertIn("OTHER=keep\n", env)
            self.assertIn(runtime.PROFILE_KEY_MARK + "\nAPI_SERVER_KEY=launch-1\n", env)
            if os.name != "nt":
                self.assertEqual((profiles / "llama-cpp" / ".env").stat().st_mode & 0o777, 0o600)
            # The next launch replaces POM's key, once, and leaves the owner's alone.
            keys = runtime.profile_api_keys(home, "launch-2")
            self.assertEqual(keys, {"llama-cpp": "launch-2", "mine": "owner-key"})
            env = (profiles / "llama-cpp" / ".env").read_text()
            self.assertNotIn("launch-1", env)
            self.assertEqual(env.count("API_SERVER_KEY="), 1)
            self.assertEqual((profiles / "mine" / ".env").read_text(), "API_SERVER_KEY=owner-key\n")
            self.assertFalse((profiles / "noconfig" / ".env").exists())

    def test_the_api_server_is_private_to_this_launch_unless_hermes_configures_it(self):
        with tempfile.TemporaryDirectory() as home:
            env, port, key = runtime.api_server(home)
            self.assertEqual(env, {"API_SERVER_KEY": key, "API_SERVER_PORT": str(port), "API_SERVER_HOST": "127.0.0.1"})
            self.assertGreaterEqual(len(key), 32)
            self.assertNotEqual(runtime.api_server(home)[2], key)
            # Hermes loads its .env over the process environment: its values are the ones in force.
            Path(home, ".env").write_text("# mine\nexport API_SERVER_KEY='my-own-key-0123456789'\n"
                                          "API_SERVER_PORT=8650 # fixed\nOTHER=1\n")
            env, port, key = runtime.api_server(home)
            self.assertEqual((port, key), (8650, "my-own-key-0123456789"))
            self.assertEqual(env["API_SERVER_HOST"], "127.0.0.1")
            Path(home, ".env").write_text("API_SERVER_PORT=nope\n")
            self.assertNotEqual(runtime.api_server(home)[1], 0)

    def test_pages_without_a_head_are_left_alone(self):
        page = b"<!doctype html><p>Opening Hermes</p><script nonce=n>x()</script>"
        self.assertEqual(runtime.seed_page(page, "script-src 'nonce-n'"), (page, "script-src 'nonce-n'"))


class Starting(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.seen.append(self.headers.get("X-Hermes-Session-Token"))
        self.send_response(503 if len(self.server.seen) < 3 else 200)
        self.send_header("Content-Length", "0")
        self.end_headers()
    def log_message(self, *_args): pass


class ReadyTests(unittest.TestCase):
    def test_ready_waits_for_the_webapp_page_not_the_port(self):
        # The gateway's port opens before the Webapp is mounted; until then it answers 503.
        upstream = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Starting)
        upstream.seen = []
        threading.Thread(target=upstream.serve_forever, daemon=True).start()
        child = type("Child", (), {"poll": lambda self: None})()
        try:
            runtime.wait_ready(child, upstream.server_port, "credential", seconds=10)
            self.assertEqual(upstream.seen, ["credential"] * 3)
        finally:
            upstream.shutdown(); upstream.server_close()

    def test_a_gateway_that_exits_fails_the_launch(self):
        child = type("Child", (), {"poll": lambda self: 1})()
        with self.assertRaisesRegex(RuntimeError, "gateway.log"):
            runtime.wait_ready(child, 9, "credential", seconds=5)


class BridgeTests(unittest.TestCase):
    def test_proxy_requires_token_and_reauthenticates_upstream(self):
        upstream = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeHermes)
        bridge = http.server.ThreadingHTTPServer(("127.0.0.1", 0), runtime.Bridge)
        bridge.secret = "p" * 32
        bridge.hermes_token = "hermes-only"
        bridge.target = upstream.server_port
        self.bridge = bridge
        threads = [threading.Thread(target=s.serve_forever, daemon=True) for s in (upstream, bridge)]
        for thread in threads: thread.start()
        try:
            for token, expected in ((None, 401), ("bad", 401), (bridge.secret, 200)):
                client = http.client.HTTPConnection("127.0.0.1", bridge.server_port)
                headers = {"Authorization": "Bearer browser-private", "X-Forwarded-Prefix": "/evil",
                           "X-Hermes-Session-Token": runtime.PLACEHOLDER}
                if token: headers["x-pom-plugin-token"] = token
                client.request("GET", "/api/status", headers=headers)
                reply = client.getresponse()
                body = reply.read().decode()
                self.assertEqual(reply.status, expected)
                if expected == 200:
                    self.assertTrue(body.endswith("|/api/ui/plugins/hermes/proxy|hermes-only|"), body)
                    self.assertNotIn("browser-private", body)
                client.close()
            client = http.client.HTTPConnection("127.0.0.1", bridge.server_port)
            client.request("POST", "/api/upload", body=[b"a" * 32768, b"b" * 32768],
                           headers={"x-pom-plugin-token": bridge.secret}, encode_chunked=True)
            reply = client.getresponse()
            self.assertEqual(reply.status, 200)
            self.assertEqual(reply.read(), b"a" * 32768 + b"b" * 32768)
            client.close()
            # The page is signed in with the placeholder, framed by POM, and never sees the credential.
            client = http.client.HTTPConnection("127.0.0.1", bridge.server_port)
            client.request("GET", "/", headers={"x-pom-plugin-token": bridge.secret, "Accept": "text/html",
                                                "Accept-Encoding": "gzip"})
            reply = client.getresponse()
            page = reply.read().decode()
            self.assertEqual(reply.status, 200)
            self.assertNotIn("gzip", reply.getheader("X-Seen-Accept-Encoding"))
            self.assertIn(runtime.SEED, page)
            self.assertLess(page.index("boot()"), page.index(runtime.SEED))
            csp = reply.getheader("Content-Security-Policy")
            self.assertIn("frame-ancestors 'self'", csp)
            self.assertNotIn("'none'; frame", csp.replace("default-src 'none'; ", ""))
            self.assertIn("'sha256-boot'", csp)
            digest = runtime.base64.b64encode(runtime.hashlib.sha256(runtime.SEED.encode()).digest()).decode()
            self.assertIn(f"'sha256-{digest}'", csp)
            self.assertNotIn("hermes-only", page)
            client.close()
            client = http.client.HTTPConnection("127.0.0.1", bridge.server_port)
            client.request("POST", "/webapp/window-session", body=b"", headers={"x-pom-plugin-token": bridge.secret})
            reply = client.getresponse()
            self.assertEqual(json_loads(reply.read()), {"token": runtime.PLACEHOLDER})
            client.close()
        finally:
            for server in (bridge, upstream): server.shutdown(); server.server_close()

    def test_websocket_upgrade_sends_each_header_once(self):
        # POM (hyper) forwards header names in lowercase; uvicorn answers 426 to
        # a duplicated Upgrade, which broke every Hermes WebSocket behind POM.
        upstream = socket.socket()
        upstream.bind(("127.0.0.1", 0))
        upstream.listen(1)
        seen = {}
        def accept():
            conn, _ = upstream.accept()
            head = b""
            while b"\r\n\r\n" not in head: head += conn.recv(4096)
            seen["head"] = head.decode()
            conn.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
            conn.close()
        threading.Thread(target=accept, daemon=True).start()
        bridge = http.server.ThreadingHTTPServer(("127.0.0.1", 0), runtime.Bridge)
        bridge.secret = "p" * 32
        bridge.hermes_token = "hermes-only"
        bridge.target = upstream.getsockname()[1]
        threading.Thread(target=bridge.serve_forever, daemon=True).start()
        try:
            with socket.create_connection(("127.0.0.1", bridge.server_port)) as client:
                client.sendall(("GET /api/ws?token=t HTTP/1.1\r\nhost: localhost:8080\r\nupgrade: websocket\r\n"
                                "connection: Upgrade\r\nsec-websocket-key: a2V5a2V5a2V5a2V5a2V5aw==\r\n"
                                "sec-websocket-version: 13\r\norigin: http://localhost:8080\r\n"
                                f"x-pom-plugin-token: {bridge.secret}\r\n\r\n").encode())
                reply = client.recv(4096)
            self.assertTrue(reply.startswith(b"HTTP/1.1 101"), reply)
            names = [line.split(":", 1)[0].lower() for line in seen["head"].split("\r\n")[1:] if line]
            for name in ("host", "upgrade", "connection", "origin", "x-hermes-session-token"):
                self.assertEqual(names.count(name), 1, seen["head"])
            self.assertIn(f"Origin: http://127.0.0.1:{bridge.target}\r\n", seen["head"])
            self.assertNotIn("authorization", names)
        finally:
            bridge.shutdown(); bridge.server_close(); upstream.close()

FAKE_DASHBOARD = r"""
import json, subprocess, sys, time
home = sys.argv[1]
sleep = "import time; time.sleep(60)"
stubborn = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)"
tui = subprocess.Popen([sys.executable, "-c", sleep], start_new_session=True)
middle = subprocess.Popen([sys.executable, "-c", "import subprocess, sys; print(subprocess.Popen([sys.executable, '-c', "
                           + repr(stubborn) + "], start_new_session=True, stdout=subprocess.DEVNULL).pid)"], stdout=subprocess.PIPE, text=True)
orphan = int(middle.communicate()[0])
open(home + "/pids", "w").write(json.dumps([tui.pid, orphan]))
time.sleep(60)
"""

DRIVER = r"""
import importlib.util, json, os, subprocess, sys, time
spec = importlib.util.spec_from_file_location("runtime", sys.argv[1])
runtime = importlib.util.module_from_spec(spec); spec.loader.exec_module(runtime)
home = sys.argv[2]
runtime.adopt_orphans()
child = subprocess.Popen([sys.executable, "-c", sys.argv[3], home], start_new_session=True)
while not os.path.exists(home + "/pids"): time.sleep(0.05)
time.sleep(0.3)
started = time.monotonic()
runtime.stop_hermes(child, home)
zombies = []
for entry in filter(str.isdigit, os.listdir("/proc")):
    try:
        fields = open(f"/proc/{entry}/stat").read().rsplit(")", 1)[1].split()
    except OSError:
        continue
    if fields[0] == "Z" and int(fields[1]) == os.getpid():
        zombies.append(int(entry))
print(json.dumps({"dashboard": child.pid, "seconds": time.monotonic() - started, "zombies": zombies}))
"""

def alive(pid):
    try:
        with open(f"/proc/{pid}/stat") as stat:
            return stat.read().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False

WATCH_DRIVER = r"""
import importlib.util, signal, subprocess, sys
spec = importlib.util.spec_from_file_location("runtime", sys.argv[1])
runtime = importlib.util.module_from_spec(spec); spec.loader.exec_module(runtime)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(0.3)"])
runtime.watch_hermes(child, interval=0.1)
sys.stdin.buffer.read(1)
"""

class FakeProfiles(http.server.BaseHTTPRequestHandler):
    """The Webapp's `/api/profiles`, creating the profile's home as Hermes does."""
    seen = []

    def answer(self, status, payload):
        data = runtime.json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = json_loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        FakeProfiles.seen.append(("POST", self.path, self.headers.get("X-Hermes-Session-Token"), body))
        if body["name"] == "taken":
            return self.answer(409, {"detail": "Profile 'taken' already exists"})
        home = Path(self.server.home) / "profiles" / body["name"]
        home.mkdir(parents=True)
        (home / "config.yaml").write_text("{}\n")
        (home / ".env").write_text("POM_API_KEY=mirrored\n")
        self.answer(200, {"ok": True, "name": body["name"], "path": str(home), "model_set": True,
                          "model_error": "", "warnings": []})

    def do_DELETE(self):
        FakeProfiles.seen.append(("DELETE", self.path, self.headers.get("X-Hermes-Session-Token"), None))
        self.answer(200, {"ok": True, "path": "/somewhere"})

    def do_GET(self):
        self.answer(200, {"profiles": [
            {"name": "default", "is_default": True, "path": "/h", "model": "m", "provider": "pom",
             "description": "", "skill_count": 3, "gateway_running": True},
            {"name": "mail", "is_default": False, "path": "/h/profiles/mail", "description": "Mail"}]})

    def log_message(self, *_args): pass


class AgentTests(unittest.TestCase):
    def test_only_the_supervisor_changes_agents_and_a_new_one_gets_the_launch_key(self):
        with tempfile.TemporaryDirectory() as home:
            upstream = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeProfiles)
            upstream.home = home
            bridge = http.server.ThreadingHTTPServer(("127.0.0.1", 0), runtime.Bridge)
            bridge.secret, bridge.control = "p" * 32, "c" * 64
            bridge.hermes_token, bridge.target = "hermes-only", upstream.server_port
            bridge.base, bridge.home, bridge.api_key, bridge.child_env = Path(home), home, "launch-key", {}
            for server in (upstream, bridge):
                threading.Thread(target=server.serve_forever, daemon=True).start()

            def ask(method, path, body=None, **headers):
                client = http.client.HTTPConnection("127.0.0.1", bridge.server_port)
                data = runtime.json.dumps(body).encode() if body is not None else None
                client.request(method, path, data, headers)
                reply = client.getresponse()
                data = reply.read()
                answer = (reply.status, json_loads(data) if "json" in (reply.getheader("Content-Type") or "") else None)
                client.close()
                return answer

            try:
                FakeProfiles.seen.clear()
                # POM's proxy (the browser) holds the plugin token, never the control secret.
                for headers in ({}, {"x-pom-plugin-token": bridge.secret}, {"x-pom-bridge-control": "bad"}):
                    status, _ = ask("POST", "/_pom/agents", {"name": "mail"}, **headers)
                    self.assertEqual(status, 404)
                self.assertEqual(FakeProfiles.seen, [])
                control = {"x-pom-bridge-control": bridge.control}
                status, reply = ask("POST", "/_pom/agents", {"name": "mail", "soul": "Be brief.", "provider": "pom",
                                                             "model": "glm", "mcp": {"url": "u", "key": "k"},
                                                             "extra": "dropped"}, **control)
                self.assertEqual(status, 200)
                self.assertEqual(reply["agent"], "mail")
                self.assertEqual(reply["key"], "launch-key")
                # No pom_provider.py next to it here: the agent is made, POM's tools wait for the next start.
                self.assertIn("POM's tools", " ".join(reply["warnings"]))
                self.assertEqual(FakeProfiles.seen[-1], ("POST", "/api/profiles", "hermes-only",
                                 {"name": "mail", "soul": "Be brief.", "provider": "pom", "model": "glm"}))
                env = (Path(home) / "profiles" / "mail" / ".env").read_text()
                self.assertEqual(env, "POM_API_KEY=mirrored\n" + runtime.PROFILE_KEY_MARK
                                 + "\nAPI_SERVER_KEY=launch-key\n")
                status, reply = ask("POST", "/_pom/agents", {"name": "taken"}, **control)
                self.assertEqual((status, reply), (409, {"error": "Profile 'taken' already exists"}))
                for bad in ("default", "../x", "Mail"):
                    self.assertEqual(ask("POST", "/_pom/agents", {"name": bad}, **control)[0], 400)
                self.assertEqual(ask("DELETE", "/_pom/agents/default", **control)[0], 400)
                self.assertEqual(ask("DELETE", "/_pom/agents/..%2Fx", **control)[0], 404)
                status, reply = ask("DELETE", "/_pom/agents/mail", **control)
                self.assertEqual((status, reply), (200, {"agent": "mail"}))
                self.assertEqual(FakeProfiles.seen[-1][:3], ("DELETE", "/api/profiles/mail", "hermes-only"))
                status, reply = ask("GET", "/_pom/agents", **control)
                self.assertEqual(reply, {"agents": [
                    {"name": "default", "is_default": True, "model": "m", "provider": "pom", "skill_count": 3},
                    {"name": "mail", "is_default": False, "description": "Mail"}]})
            finally:
                for server in (bridge, upstream): server.shutdown(); server.server_close()


class WatchTests(unittest.TestCase):
    @unittest.skipIf(sys.platform == "win32", "SIGTERM to self is POSIX")
    def test_the_bridge_exits_when_its_gateway_exits(self):
        # The supervisor only notices a dead bridge: a gateway that died
        # under a live bridge left POM showing a blank Hermes screen.
        import subprocess
        bridge = subprocess.Popen([sys.executable, "-c", WATCH_DRIVER, str(Path(runtime.__file__))],
                                  stdin=subprocess.PIPE)
        try:
            self.assertEqual(bridge.wait(timeout=5), 0)
        finally:
            if bridge.poll() is None: bridge.kill()

class ShutdownTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform.startswith("linux"), "subreaper adoption is Linux-only")
    def test_stop_ends_detached_descendants_and_the_recorded_gateway(self):
        import json, subprocess, tempfile
        with tempfile.TemporaryDirectory() as home:
            # A gateway outside the tree, found only through Hermes's own gateway.pid.
            gateway = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)", "hermes_cli"],
                                       start_new_session=True)
            with open(home + "/gateway.pid", "w") as record:
                json.dump({"pid": gateway.pid, "kind": "hermes-gateway", "hermes_home": home}, record)
            try:
                out = subprocess.run([sys.executable, "-c", DRIVER, str(Path(runtime.__file__)), home, FAKE_DASHBOARD],
                                     capture_output=True, text=True, timeout=30)
                self.assertEqual(out.returncode, 0, out.stderr)
                report = json.loads(out.stdout)
                gateway.wait(timeout=5)
                with open(home + "/pids") as pids:
                    for pid in [report["dashboard"], *json.load(pids)]:
                        self.assertFalse(alive(pid), pid)
                self.assertLess(report["seconds"], 5)
                self.assertEqual(report["zombies"], [])
            finally:
                if gateway.poll() is None: gateway.kill()

if __name__ == "__main__": unittest.main()
