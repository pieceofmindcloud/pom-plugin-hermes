"""Loopback bridge to the Hermes Webapp, using Hermes PM's managed Python on every platform.

The gateway serves the browser-hosted Hermes Desktop (the Webapp). Its browser
credential stays here: the page holds only a placeholder, which the bridge
replaces with the real token on every request.
"""
import base64
import hashlib
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import select
import signal
import socket
import subprocess
import sys
import time

PREFIX = "/api/ui/plugins/hermes/proxy"
# What the page keeps as its Webapp sign-in; never a credential.
PLACEHOLDER = "pom"
MAX_REWRITE = 16 * 1024 * 1024
# The Webapp reads its grant from this tab's sessionStorage (browser-launch-session.ts).
SEED = ("try{sessionStorage.setItem('hermes.webapp.session.v1:'+JSON.stringify([location.origin,"
        + json.dumps(PREFIX).replace('"', "'") + "]),'" + PLACEHOLDER + "')}catch(e){}")


def frame_policy(csp):
    """Let POM's own origin frame the Webapp, which forbids every frame."""
    return csp.replace("frame-ancestors 'none'", "frame-ancestors 'self'")


def seed_page(html, csp):
    """Sign the Webapp page in with the placeholder, allowing the script by its hash."""
    if b"</head>" not in html:
        return html, csp
    html = html.replace(b"</head>", f"<script>{SEED}</script></head>".encode(), 1)
    if csp and "script-src " in csp:
        digest = base64.b64encode(hashlib.sha256(SEED.encode()).digest()).decode()
        csp = csp.replace("script-src ", f"script-src 'sha256-{digest}' ", 1)
    return html, csp


def withhold_token(body):
    """A child window's handoff answers with the credential: give the page the placeholder."""
    try:
        payload = json.loads(body)
    except ValueError:
        return b"{}"
    if isinstance(payload, dict) and "token" in payload:
        payload["token"] = PLACEHOLDER
    return json.dumps(payload).encode()


def dotenv_values(path, names):
    """The plain values `names` take in a Hermes `.env`; Hermes loads that file over the process
    environment, so a value there wins over the one the bridge passes."""
    found = {}
    try:
        lines = Path(path).read_text(encoding="utf-8-sig").splitlines()
    except (OSError, ValueError):
        return found
    for line in lines:
        line = line.strip()
        if line.startswith("export "):
            line = line[7:].lstrip()
        name, sep, value = line.partition("=")
        name, value = name.strip(), value.strip()
        if sep and name in names:
            if len(value) >= 2 and value[0] == value[-1] and value[0] in "'\"":
                value = value[1:-1]
            elif " #" in value:
                value = value.split(" #", 1)[0].rstrip()
            found[name] = value
    return found


def api_server(home):
    """`(environment, port, key)` of the Hermes API server POM's tools drive: a loopback listener
    with a per-launch key, unless the Hermes `.env` already configures it (then its values)."""
    own = dotenv_values(Path(home) / ".env", ("API_SERVER_KEY", "API_SERVER_PORT", "API_SERVER_HOST"))
    key = own.get("API_SERVER_KEY") or secrets.token_urlsafe(32)
    port = own.get("API_SERVER_PORT")
    if not (port or "").isdigit() or not 0 < int(port) < 65536:
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = str(reservation.getsockname()[1])
    environment = {"API_SERVER_KEY": key, "API_SERVER_PORT": port,
                   "API_SERVER_HOST": own.get("API_SERVER_HOST") or "127.0.0.1"}
    return environment, int(port), key


def write_browser_token(home):
    """A fresh Webapp browser credential for this launch, user-only, where the gateway reads it
    (gateway/webapp_listener.browser_session_token)."""
    folder = Path(home) / "webapp"
    folder.mkdir(mode=0o700, parents=True, exist_ok=True)
    if os.name != "nt":
        os.chmod(folder, 0o700)
    token = secrets.token_urlsafe(32)
    temporary = folder / f".session-token.{os.getpid()}"
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as output:
        output.write(token + "\n")
    os.replace(temporary, folder / "session-token")
    return token


class Bridge(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def handle_request(self):
        token = self.headers.get("x-pom-plugin-token", "")
        if not secrets.compare_digest(token, self.server.secret):
            self.send_error(401)
            return
        # POM authenticates the browser, strips its Authorization and checks
        # Origin before attaching the private x-pom-plugin-token.
        target = self.server.target
        headers = {key: value for key, value in self.headers.items() if key.lower() not in
                   ("host", "connection", "x-pom-plugin-token", "authorization", "cookie", "x-forwarded-prefix",
                    "x-hermes-session-token", "content-length", "transfer-encoding")}
        if "text/html" in self.headers.get("Accept", ""):
            # A page the bridge may rewrite must arrive uncompressed.
            headers = {key: value for key, value in headers.items() if key.lower() != "accept-encoding"}
        headers["Host"] = f"127.0.0.1:{target}"
        headers["X-Forwarded-Prefix"] = PREFIX
        headers["X-Hermes-Session-Token"] = self.server.hermes_token
        if self.headers.get("Upgrade", "").lower() == "websocket":
            self.websocket(headers, target)
            return
        chunked = self.headers.get("Transfer-Encoding", "").lower() == "chunked"
        if self.headers.get("Transfer-Encoding") and not chunked:
            self.send_error(400)
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            self.send_error(400)
            return
        if length < 0 or length > 512 * 1024 * 1024:
            self.send_error(413)
            return
        if chunked and self.headers.get("Content-Length"):
            self.send_error(400)
            return
        body = self.request_body(chunked, length) if chunked or length else None
        connection = http.client.HTTPConnection("127.0.0.1", target, timeout=120)
        try:
            connection.request(self.command, self.path, body, headers)
            response = connection.getresponse()
            rewrite = self.rewriter(response)
            if rewrite is not None:
                body = response.read(MAX_REWRITE + 1)
                if len(body) > MAX_REWRITE:
                    raise OSError("Hermes page too large to rewrite")
            csp = response.getheader("Content-Security-Policy")
            if rewrite is not None:
                body, csp = rewrite(body, csp)
            self.send_response_only(response.status, response.reason)
            for key, value in response.getheaders():
                if key.lower() not in ("transfer-encoding", "connection", "content-length", "set-cookie", "x-frame-options",
                                       "content-security-policy"):
                    self.send_header(key, value)
            if csp:
                self.send_header("Content-Security-Policy", frame_policy(csp))
            if rewrite is not None:
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)
                return
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()
            while block := response.read1(64 * 1024):
                self.wfile.write(f"{len(block):x}\r\n".encode() + block + b"\r\n")
                self.wfile.flush()
            self.wfile.write(b"0\r\n\r\n")
        except (OSError, ConnectionError):
            self.close_connection = True
        finally:
            connection.close()
            self.close_connection = True

    def rewriter(self, response):
        """How this response must change before it reaches the page, or None to stream it."""
        if response.status != 200:
            return None
        path = self.path.split("?", 1)[0]
        if self.command == "POST" and path == "/webapp/window-session":
            return lambda body, csp: (withhold_token(body), csp)
        kind = response.getheader("Content-Type", "")
        if self.command == "GET" and kind.startswith("text/html") and not response.getheader("Content-Encoding"):
            return seed_page
        return None

    def request_body(self, chunked, length):
        # POM streams request bodies with chunked encoding. Re-chunk to Hermes;
        # never buffer a whole upload in the plugin process.
        total = 0
        if chunked:
            while True:
                line = self.rfile.readline(100)
                size = int(line.split(b";", 1)[0].strip(), 16)
                if size < 0 or total + size > 512 * 1024 * 1024:
                    raise ValueError("Hermes upload too large")
                if size == 0:
                    while self.rfile.readline(8192) not in (b"\r\n", b"\n", b""):
                        pass
                    return
                remaining = size
                while remaining:
                    block = self.rfile.read(min(remaining, 64 * 1024))
                    if not block:
                        raise ValueError("Truncated Hermes upload")
                    remaining -= len(block)
                    total += len(block)
                    yield block
                if self.rfile.read(2) != b"\r\n":
                    raise ValueError("Invalid Hermes upload framing")
        else:
            while total < length:
                block = self.rfile.read(min(length - total, 64 * 1024))
                if not block:
                    raise ValueError("Truncated Hermes upload")
                total += len(block)
                yield block

    def websocket(self, headers, target):
        # POM sends lowercase names; a second Upgrade makes uvicorn answer 426.
        had_origin = any(key.lower() == "origin" for key in headers)
        headers = {key: value for key, value in headers.items() if key.lower() not in ("upgrade", "origin")}
        upstream = socket.create_connection(("127.0.0.1", target), timeout=10)
        try:
            headers["Upgrade"] = "websocket"
            headers["Connection"] = "Upgrade"
            if had_origin:
                headers["Origin"] = f"http://127.0.0.1:{target}"
            request = f"{self.command} {self.path} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in headers.items()) + "\r\n"
            upstream.sendall(request.encode())
            response = b""
            while b"\r\n\r\n" not in response and len(response) < 65536:
                block = upstream.recv(4096)
                if not block:
                    return
                response += block
            self.connection.sendall(response)
            if not response.startswith(b"HTTP/1.1 101"):
                return
            self.close_connection = True
            upstream.settimeout(None)
            for sock in (self.connection, upstream):
                sock.setblocking(False)
            while True:
                ready, _, _ = select.select((self.connection, upstream), (), (), 30)
                for sock in ready:
                    try:
                        block = sock.recv(65536)
                        if not block:
                            return
                        (upstream if sock is self.connection else self.connection).sendall(block)
                    except (OSError, ConnectionError):
                        return
        finally:
            upstream.close()

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_OPTIONS = handle_request


def adopt_orphans():
    """Linux: Hermes detaches some children (each TUI and terminal in its own
    session); as subreaper the bridge inherits them instead of PID 1, so closing
    the plugin finds and reaps every one."""
    if not sys.platform.startswith("linux"):
        return False
    import ctypes
    try:
        return ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) == 0  # PR_SET_CHILD_SUBREAPER
    except (OSError, AttributeError):
        return False


def reap_orphans(keep):
    """Collect adopted zombies, leaving `keep` (the Popen gateway) to Popen."""
    while True:
        try:
            info = os.waitid(os.P_ALL, 0, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            return
        if info is None or info.si_pid == keep:
            return
        try:
            os.waitpid(info.si_pid, os.WNOHANG)
        except ChildProcessError:
            return


def process_parents():
    parents = {}
    if os.path.isdir("/proc"):
        for entry in os.listdir("/proc"):
            if entry.isdigit():
                try:
                    with open(f"/proc/{entry}/stat") as stat:
                        fields = stat.read().rsplit(")", 1)[1].split()
                except OSError:
                    continue
                if fields[0] != "Z":
                    parents[int(entry)] = int(fields[1])
        return parents
    listing = subprocess.run(["ps", "-A", "-o", "pid=,ppid="], capture_output=True, text=True).stdout
    for line in listing.splitlines():
        pid, ppid = line.split()
        parents[int(pid)] = int(ppid)
    return parents


def hermes_processes(root, home):
    """The bridge's live descendants plus the gateway Hermes recorded for this
    home, which leaves the tree where there is no subreaper (macOS, Windows)."""
    parents = process_parents()
    found, frontier = set(), {root}
    while frontier:
        frontier = {pid for pid, ppid in parents.items() if ppid in frontier and pid not in found}
        found |= frontier
    try:
        record = json.loads((Path(home) / "gateway.pid").read_text())
        pid = int(record["pid"])
        if Path(record.get("hermes_home", "")) == Path(home) and pid in parents and pid != os.getpid():
            found.add(pid)
    except (OSError, ValueError, KeyError, TypeError):
        pass
    return found


def stop_hermes(child, home, grace=2.0):
    """End the gateway and everything Hermes left running for this home."""
    if os.name == "nt":
        targets = {child.pid} | hermes_processes(child.pid, home)
        for pid in targets:
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(pid)], capture_output=True)
        child.wait()
        return
    started = time.monotonic()
    deadline = started + grace
    signalled = set()
    while True:
        alive = hermes_processes(os.getpid(), home)
        if not alive:
            break
        hard = time.monotonic() >= deadline
        for pid in alive if hard else alive - signalled:
            try:
                os.kill(pid, signal.SIGKILL if hard else signal.SIGTERM)
            except (ProcessLookupError, PermissionError):
                pass
        signalled |= alive
        time.sleep(0.05)
        child.poll()
        reap_orphans(child.pid)
    child.wait()
    reap_orphans(None)
    print(f"stopped {len(signalled)} Hermes processes in {time.monotonic() - started:.1f}s", file=sys.stderr, flush=True)


def watch_hermes(child, home=None, interval=2.0):
    """End the bridge when its gateway exits: the supervisor watches the
    bridge, so a gateway dead under a live bridge would go unnoticed."""
    import threading

    def watch():
        while child.poll() is None:
            time.sleep(interval)
        if os.name == "nt":
            # SIGTERM to self would terminate at once, skipping the cleanup.
            stop_hermes(child, home)
            os._exit(0)
        os.kill(os.getpid(), signal.SIGTERM)

    threading.Thread(target=watch, daemon=True).start()


def wait_ready(child, port, token, seconds=180.0):
    """Wait until the gateway serves the Webapp page: its port opens before the
    page is mounted, and answers 503 until then."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if child.poll() is not None:
            raise RuntimeError("Hermes gateway exited; see gateway.log")
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            connection.request("GET", "/", headers={"X-Forwarded-Prefix": PREFIX, "X-Hermes-Session-Token": token,
                                                    "Accept": "text/html"})
            response = connection.getresponse()
            response.read()
            if response.status == 200:
                return
        except (OSError, http.client.HTTPException):
            pass
        finally:
            connection.close()
        time.sleep(0.5)
    raise RuntimeError("Hermes gateway did not start; see gateway.log")


def serve(base, home, workspace):
    adopt_orphans()
    # PDEATHSIG and POM stopping the host arrive as SIGTERM: still run the cleanup.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    hermes_token = write_browser_token(home)
    env = os.environ.copy()
    # The gateway keeps the Webapp's credential in the home; a provisioned one would be a second key.
    env.pop("HERMES_DASHBOARD_SESSION_TOKEN", None)
    env.update({"HERMES_HOME": str(home), "HERMES_RUNTIME_DIR": str(base / "tools"),
                "PYTHONPATH": str(base / "source")})
    # The default terminal.cwd (".") sends the gateway's agents to MESSAGING_CWD, else HOME
    # (Hermes's own home here): point them at POM's workspace.
    env.setdefault("MESSAGING_CWD", str(workspace))
    if os.name != "nt":
        env["HOME"] = str(home)
    else:
        env["USERPROFILE"] = str(home)
    # Hermes's Bot Desktop (Xvnc + Xfce, `src/desktop.rs`) is installed without root under the
    # plugin; Hermes finds its programs by name.
    desktop = base / "desktop"
    if (desktop / ".ready").is_file():
        env["PATH"] = os.pathsep.join([str(desktop / "bin"), env.get("PATH") or "/usr/bin:/bin"])
    # The API server POM's MCP tools use (`src/tools.rs`); its port and key go only to the supervisor.
    api_environment, api_port, api_key = api_server(home)
    env.update(api_environment)
    log = (base / "gateway.log").open("ab", buffering=0)
    child = subprocess.Popen([sys.executable, "-m", "hermes_cli.main", "gateway", "run", "--replace",
                              "--listen", f"127.0.0.1:{port}"],
                             cwd=workspace, env=env, stdin=subprocess.DEVNULL,
                             stdout=log, stderr=log, start_new_session=(os.name != "nt"),
                             creationflags=(subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0))
    try:
        wait_ready(child, port, hermes_token)
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Bridge)
        server.daemon_threads = True
        server.secret = secrets.token_hex(32)
        server.hermes_token = hermes_token
        server.target = port
        print(json.dumps({"status": "ready", "port": server.server_port, "token": server.secret,
                          "api": {"port": api_port, "key": api_key}}), flush=True)
        import threading
        threading.Thread(target=server.serve_forever, daemon=True).start()
        if os.name != "nt":
            threading.Thread(target=lambda: [reap_orphans(child.pid) or time.sleep(5) for _ in iter(int, 1)],
                             daemon=True).start()
        watch_hermes(child, home)
        while sys.stdin.buffer.read(1):
            pass
        server.shutdown()
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        stop_hermes(child, home)
        log.close()


if __name__ == "__main__":
    if sys.argv[1] == "serve":
        serve(Path(sys.argv[2]), Path(sys.argv[3]), Path(sys.argv[4]))
