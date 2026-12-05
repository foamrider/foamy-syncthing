"""Runs the native core (`stream`) as a process for the black-box tests, with
a temporary HOME, a fake Syncthing (tests/fake_syncthing.py), and fake
`systemctl`, `busctl` and `syncthing` executables on a PATH that holds
nothing else.

FOAMY_HELPER: JSON argv prefix of the helper binary; the core runs as
`<prefix> stream <flags>`. The default is this machine's bundled helper,
bin/<machine>/foamy-syncthing-helper (bin/aarch64/… also runs here through
qemu binfmt)."""

import json
import os
import unittest
import platform
import queue
import select
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import uuid
from pathlib import Path

import fake_syncthing

ROOT = Path(__file__).resolve().parents[1]
UNIT = "syncthing.service"
PLUGIN_FLAGS = [
    "--probe-interval-seconds",
    "15",
    "--lifecycle-kind",
    "systemd-user",
    "--lifecycle-authorized",
    "--lifecycle-unit",
    UNIT,
]


def helper_prefix():
    if os.environ.get("FOAMY_HELPER"):
        return [
            str(Path(part).resolve()) if i == 0 and not os.path.isabs(part) else part
            for i, part in enumerate(json.loads(os.environ["FOAMY_HELPER"]))
        ]
    return [str(ROOT / "bin" / platform.machine() / "foamy-syncthing-helper")]


SYSTEMCTL = r"""#!/usr/bin/python3 -I
import json, os, sys, time
args = sys.argv[1:]
with open(os.environ["FAKE_CALLS"], "a") as log:
    log.write(json.dumps(["systemctl"] + args) + "\n")
path = os.environ["FAKE_SYSTEMCTL_STATE"]
with open(path) as source:
    state = json.load(source)
if state.get("fail"):
    sys.exit(1)
if args[:2] == ["--user", "show"]:
    if "after_show" in state:
        following = dict(state)
        following.update(following.pop("after_show"))
        with open(path + ".new", "w") as output:
            json.dump(following, output)
        os.replace(path + ".new", path)
    if "show_delay" in state:
        time.sleep(state["show_delay"])
    # As systemd 262 prints them: only the properties asked for, ExecStart's
    # argv joined by spaces without the unit file's quotes (so the text can't
    # say where an argument with a space ends), and an Environment entry with
    # a space in double quotes.
    for arg in args[2:]:
        if not arg.startswith("--property="):
            continue
        key = arg[len("--property="):]
        value = str(state.get(key, "")) if key == "MainPID" else state.get(key, "")
        if key == "MainPID" and state["ActiveState"] in ("inactive", "failed"):
            value = "0"
        if key == "ExecStart" and value:
            value = (
                "{ path=" + value[0] + " ; argv[]=" + " ".join(value) + " ; ignore_errors=no ; "
                "start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }"
            )
        elif key in ("ExecStart", "Environment"):
            value = " ".join('"' + entry + '"' if " " in entry else entry for entry in value)
        print(key + "=" + value)
elif len(args) == 3 and args[0] == "--user" and args[1] in ("start", "stop"):
    # "action_gate": a path; the Start or Stop waits (up to 30 s) until it exists.
    gate = state.get("action_gate")
    until = time.monotonic() + 30
    while gate and not os.path.exists(gate) and time.monotonic() < until:
        time.sleep(0.02)
    if state.get("fail_action"):
        print("Failed to " + args[1] + " unit: private-Canary-847", file=sys.stderr)
        sys.exit(1)
    state["ActiveState"] = "active" if args[1] == "start" else "inactive"
    state.update(state.get("after_action", {}))
    with open(path + ".new", "w") as output:
        json.dump(state, output)
    os.replace(path + ".new", path)
else:
    sys.exit(2)
"""

# The unit's ExecStart and Environment as systemd's bus holds them, every
# argument whole, in busctl's `--json=short` form. Only the exact read of the
# harness's unit is answered. "busctl": "fail" or "hang" in the unit state
# makes it fail or never answer.
BUSCTL = r"""#!/usr/bin/python3 -I
import json, os, shutil, sys, time
args = sys.argv[1:]
with open(os.environ["FAKE_CALLS"], "a") as log:
    log.write(json.dumps(["busctl"] + args) + "\n")
with open(os.environ["FAKE_SYSTEMCTL_STATE"]) as source:
    state = json.load(source)
if state.get("busctl") == "hang":
    time.sleep(60)
elif "bus_delay" in state:
    time.sleep(state["bus_delay"])
read = ["--user", "--json=short", "get-property", "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1/unit/syncthing_2eservice", "org.freedesktop.systemd1.Service",
        "ExecStart", "Environment", "EnvironmentFiles", "UnsetEnvironment"]
manager = read[:4] + ["/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "Environment"]
if args == manager:
    defaults = [k + "=" + os.environ[k] for k in ("HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME") if k in os.environ]
    print(json.dumps({"type": "as", "data": state.get("ManagerEnvironment", defaults)}))
    sys.exit(0)
if args != read or state.get("busctl") == "fail":
    print("Failed to get property ExecStart: private-Canary-847", file=sys.stderr)
    sys.exit(1)
if state.pop("replace_during_bus_read", False):
    state["InvocationID"] = "f" * 32
    with open(os.environ["FAKE_SYSTEMCTL_STATE"], "w") as output:
        json.dump(state, output)
argv = state.get("ExecStart", [])
commands = []
if argv:
    program = shutil.which("syncthing") if argv[0] == "/usr/bin/syncthing" else argv[0]
    commands.append([program, argv, False, 0, 0, 0, 0, 0, 0, 0])
print(json.dumps({"type": "a(sasbttttuii)", "data": commands}, separators=(",", ":")))
print(json.dumps({"type": "as", "data": state.get("Environment", [])}, separators=(",", ":")))
print(json.dumps({"type": "a(sb)", "data": state.get("EnvironmentFiles", [])}))
print(json.dumps({"type": "as", "data": state.get("UnsetEnvironment", [])}))
"""

# The Python executable stands in for a native syncthing. Its two subcommands
# are scripts in the fixture cwd, so /proc exposes the real executable and argv.
PATHS = r"""
import json, os
if "UNRELATED" in os.environ:
    raise SystemExit(1)
if "FAKE_CALLS" in os.environ:
    with open(os.environ["FAKE_CALLS"], "a") as log:
        log.write(json.dumps(["syncthing", "paths"]) + "\n")
if "FAKE_SYNCTHING_CONFIG" in os.environ:
    path = os.environ["FAKE_SYNCTHING_CONFIG"]
else:
    if bool(os.environ.get("STCONFDIR")) != bool(os.environ.get("STDATADIR")):
        raise SystemExit(1)
    home = os.environ.get("STCONFDIR") or os.environ.get("STHOMEDIR")
    if not home:
        state = os.environ.get("XDG_STATE_HOME") or os.path.join(os.environ["HOME"], ".local/state")
        legacy = os.path.join(os.environ.get("XDG_CONFIG_HOME", os.path.join(os.environ["HOME"], ".config")), "syncthing")
        home = legacy if os.path.isfile(os.path.join(legacy, "config.xml")) else os.path.join(state, "syncthing")
    path = os.path.join(home, "config.xml")
print("Configuration file:\n\t" + path + "\n")
print("Database location:\n\t" + os.path.join(os.getcwd(), "index-v2") + "\n")
"""


# In monitor mode only the direct child owns the lock. waitid lets tests observe its exit both
# before and after the monitor reaps it, while the advertised MainPID stays live.
SERVE = r"""
import fcntl, os, socket, sys, threading

def hold_connections():
    def hold(accepted, lifetime):
        with socket.socket(fileno=accepted), socket.socket(fileno=lifetime) as until_close:
            until_close.recv(1)

    with socket.socket(fileno=int(os.environ['FIXTURE_CONNECTIONS'])) as channel:
        while True:
            data, fds, _, _ = socket.recv_fds(channel, 1, 2)
            if not data:
                return
            threading.Thread(target=hold, args=fds, daemon=True).start()

def worker():
    extra_locks = []
    if directory := os.environ.get('FIXTURE_EXTRA_LOCK_DIR'):
        for name in os.listdir(directory):
            file = open(os.path.join(directory, name), 'rb')
            fcntl.flock(file, fcntl.LOCK_EX)
            extra_locks.append(file)
    if 'FIXTURE_CONNECTIONS' in os.environ:
        threading.Thread(target=hold_connections, daemon=True).start()
    if 'FIXTURE_LISTENER' in os.environ:
        # Listen as Syncthing does: a Unix peer's SO_PEERCRED names the
        # process that last called listen().
        listener = socket.socket(fileno=os.dup(int(os.environ['FIXTURE_LISTENER'])))
        listener.listen()
        listener.close()
    with open(os.environ['FIXTURE_LOCK'], 'w') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        os.write(1, b'1')
        for cmd in sys.stdin.buffer:
            if cmd == b'exit\n':
                return 1
            if cmd == b'drop-listener\n':
                os.close(int(os.environ['FIXTURE_LISTENER']))
            else:
                fcntl.flock(lock, {b'unlock': fcntl.LOCK_UN, b'lock': fcntl.LOCK_EX}[cmd.strip()])
            os.write(1, b'1')
    return 0

def monitor():
    while True:
        child = os.posix_spawn('/proc/self/exe', ['/usr/bin/syncthing', *sys.argv], dict(os.environ, STNORESTART='1'))
        if not os.waitid(os.P_PID, child, os.WEXITED | os.WNOWAIT).si_status:
            os.waitpid(child, 0)
            return
        os.write(1, b'1')
        cmd = sys.stdin.buffer.readline()
        os.waitpid(child, 0)
        if cmd == b'reap\n':
            os.write(1, b'1')
            cmd = sys.stdin.buffer.readline()
        if cmd != b'restart\n':
            return

if '--no-restart' in sys.argv or os.environ.get('STNORESTART') == '1':
    sys.exit(worker())
# Linux lists a child under the thread that spawned it, which need not be MainPID.
thread = threading.Thread(target=monitor)
thread.start()
thread.join()
"""


def install_fixture_executable(binary):
    # The daemon check compares executable inodes before inspecting processes.
    # Give this fixture its own inode, separate from every other Python process.
    shutil.copy("/usr/bin/python3", binary)


def fake_unit_process(directory, binary, state, defaults, server=None):
    """Give the manager a real, owned PID with its original launch environment.
    The worker owns the fixture's listener and holds each accepted TCP socket
    while the HTTP handler serves it."""
    argv = state["ExecStart"]
    state.update(MainPID=0, InvocationID=uuid.uuid4().hex)
    if argv[:2] != ["/usr/bin/syncthing", "serve"]:
        return None
    environment = dict(defaults)
    if "ManagerEnvironment" in state:
        environment = dict(field.split("=", 1) for field in state["ManagerEnvironment"])
    environment.update(field.split("=", 1) for field in state.get("Environment", []))
    environment["INVOCATION_ID"] = state["InvocationID"]
    # Stock Syncthing's monitor starts the daemon that owns the exclusive data lock.
    environment["FIXTURE_LOCK"] = str(directory / state.get("fixture_lock", "syncthing.lock"))
    pass_fds = []
    receiver = None
    if server is not None:
        pass_fds.append(server.listener())
        environment["FIXTURE_LISTENER"] = str(server.listener())
        if not server.unix and server.tls_context is None:
            sender, receiver = socket.socketpair(type=socket.SOCK_SEQPACKET)
            server.server.set_owner(sender)
            pass_fds.append(receiver.fileno())
            environment["FIXTURE_CONNECTIONS"] = str(receiver.fileno())
    (directory / "serve").write_text(SERVE)
    process = subprocess.Popen(
        argv,
        executable=binary,
        cwd=directory,
        env=environment,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        pass_fds=pass_fds,
    )
    if receiver is not None:
        receiver.close()
    if not select.select([process.stdout], [], [], 5)[0] or process.stdout.read(1) != b"1":
        finish_unit(process)
        raise RuntimeError("fixture daemon did not acquire its lock")
    state["MainPID"] = process.pid
    return process


def fixture_worker(process, command):
    process.stdin.write(command + b"\n")
    process.stdin.flush()
    if not select.select([process.stdout], [], [], 5)[0] or process.stdout.read(1) != b"1":
        raise RuntimeError("fixture daemon did not acknowledge the command")


def finish_unit(process):
    if process:
        process.stdin.close()
        process.wait(timeout=5)
        process.stdout.close()


# Runs argv[3:] in the user, mount and network namespace `unshare -rmn` made
# for it, where loopback is up and /etc/resolv.conf (bind-mounted from
# argv[2]) names one DNS server, on loopback, that takes queries and never
# answers. argv[1] is the `ip` binary. Nothing outside the namespace changes.
SILENT_DNS = r"""#!/usr/bin/python3 -I
import os, socket, subprocess, sys
ip, resolv = sys.argv[1], sys.argv[2]
subprocess.run([ip, "link", "set", "lo", "up"], check=True)
subprocess.run(["/usr/bin/mount", "--bind", resolv, "/etc/resolv.conf"], check=True)
server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
server.bind(("127.0.0.1", 53))
os.set_inheritable(server.fileno(), True)
os.execv(sys.argv[3], sys.argv[3:])
"""
# The resolver would wait 30 s for an answer (musl and Go read these options).
SILENT_RESOLV = "nameserver 127.0.0.1\noptions timeout:30 attempts:1\n"


def silent_dns_prefix(directory):
    """The argv prefix that runs a command with a DNS server that never
    answers (see SILENT_DNS), or None where unprivileged namespaces, `ip`,
    `mount` or /etc/resolv.conf are missing."""
    unshare, ip = shutil.which("unshare"), shutil.which("ip")
    if not (unshare and ip and os.path.exists("/usr/bin/mount") and os.path.exists("/etc/resolv.conf")):
        return None
    directory = Path(directory)
    (directory / "silent-dns.py").write_text(SILENT_DNS)
    (directory / "resolv.conf").write_text(SILENT_RESOLV)
    prefix = [
        unshare,
        "--user",
        "--map-root-user",
        "--mount",
        "--net",
        "/usr/bin/python3",
        "-I",
        str(directory / "silent-dns.py"),
        ip,
        str(directory / "resolv.conf"),
    ]
    try:
        probe = subprocess.run(prefix + ["/usr/bin/true"], capture_output=True, timeout=10)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return prefix if probe.returncode == 0 else None


class Core:
    """One core process against one fake Syncthing."""

    def __init__(
        self,
        tls=False,
        api_key=fake_syncthing.API_KEY,
        flags=None,
        config=True,
        systemctl=None,
        start=True,
        unix_socket=None,
        hold_listener=True,
    ):
        self.temp = tempfile.TemporaryDirectory(prefix="foamy-syncthing-core-")
        self.home = Path(self.temp.name)
        self.bin = self.home / "bin"
        self.bin.mkdir()
        self.calls_path = self.home / "calls.jsonl"
        self.calls_path.touch()
        self.systemctl_path = self.home / "systemctl.json"
        for name, source in (("systemctl", SYSTEMCTL), ("busctl", BUSCTL)):
            (self.bin / name).write_text(source)
            (self.bin / name).chmod(0o755)
        install_fixture_executable(self.bin / "syncthing")
        (self.home / "paths").write_text(PATHS)
        self.unit_process = None
        self.config_dir = self.home / "state" / "syncthing"
        self.config_dir.mkdir(parents=True)
        self.config_path = self.config_dir / "config.xml"
        certificate = None
        if tls:
            certificate = fake_syncthing.make_certificate(str(self.config_dir))
            if certificate is None:
                raise unittest.SkipTest("openssl is unavailable")
        # unix_socket: a file name in the temporary HOME for the fake's socket.
        self.syncthing = fake_syncthing.FakeSyncthing(
            self.home, tls=certificate, unix=str(self.home / unix_socket) if unix_socket else None
        )
        self.syncthing.state["paths"].update(config=str(self.config_path), lockFile=str(self.home / "syncthing.lock"))
        if config:
            self.write_config(tls=tls, api_key=api_key, address=self.syncthing.address)
        self.env = {
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.home / "config"),
            "XDG_STATE_HOME": str(self.home / "state"),
            "PATH": str(self.bin),
            "FAKE_CALLS": str(self.calls_path),
            "FAKE_SYSTEMCTL_STATE": str(self.systemctl_path),
            "LANG": "C.UTF-8",
        }
        # The fixture daemon holds the fake's listener unless a test says otherwise.
        self.hold_listener = hold_listener
        self.set_systemctl(systemctl or {})
        self.flags = PLUGIN_FLAGS if flags is None else flags
        # An argv prefix the core runs under (silent_dns_prefix).
        self.wrapper = []
        self.frames = []
        self.lines = queue.Queue()
        self.process = None
        if start:
            self.start()

    def write_config(self, tls=False, api_key=fake_syncthing.API_KEY, address=None):
        self.config_path.write_text(
            '<configuration version="37">\n'
            f'  <gui enabled="true" tls="{"true" if tls else "false"}" debugging="false">\n'
            f"    <address>{address}</address>\n"
            f"    <apikey>{api_key}</apikey>\n"
            "    <theme>default</theme>\n"
            "  </gui>\n"
            "</configuration>\n"
        )

    def set_systemctl(self, overrides):
        """The fake unit's state, which `systemctl` and `busctl` show: these
        defaults with `overrides`. ExecStart is the one command's argv and
        Environment the entries, each a list of strings."""
        state = {
            "LoadState": "loaded",
            "ActiveState": "active",
            "UnitFileState": "enabled",
            "FragmentPath": "/usr/lib/systemd/user/syncthing.service",
            "ExecStart": ["/usr/bin/syncthing", "serve", "--no-browser"],
            "Environment": [],
        }
        state.update(overrides)
        finish_unit(self.unit_process)
        defaults = {key: self.env[key] for key in ("HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME")}
        server = self.syncthing if self.hold_listener else None
        self.unit_process = fake_unit_process(self.home, self.bin / "syncthing", state, defaults, server)
        tmp = self.systemctl_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(state))
        tmp.replace(self.systemctl_path)

    def systemctl_state(self):
        return json.loads(self.systemctl_path.read_text())

    def argv(self):
        return self.wrapper + helper_prefix() + ["stream"] + self.flags

    def start(self):
        self.process = subprocess.Popen(
            self.argv(),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=self.env,
            cwd=str(self.home),
        )
        self.stderr = b""
        self.started = time.monotonic()
        threading.Thread(target=self._read, daemon=True).start()
        self.stderr_reader = threading.Thread(target=self._read_stderr, daemon=True)
        self.stderr_reader.start()

    def _read(self):
        # (arrival time, line): a frame's timing doesn't depend on when the
        # test gets round to reading it.
        for line in self.process.stdout:
            self.lines.put((time.monotonic(), line))
        self.lines.put((time.monotonic(), None))

    def _read_stderr(self):
        self.stderr = self.process.stderr.read()

    def next_frame(self, timeout=10):
        arrived, line = self.lines.get(timeout=timeout)
        if line is None:
            raise EOFError("core output ended")
        self.raw = getattr(self, "raw", b"") + line
        frame = json.loads(line)
        self.frames.append(frame)
        self.arrived = arrived
        return frame

    def wait_for(self, predicate, timeout=10, what="frame"):
        until = time.monotonic() + timeout
        while True:
            left = until - time.monotonic()
            if left <= 0:
                raise AssertionError(f"timed out waiting for {what}; frames: {self.frames[-5:]}")
            try:
                frame = self.next_frame(timeout=left)
            except queue.Empty:
                continue
            if predicate(frame):
                return frame

    def snapshot(self, predicate=lambda state: True, timeout=10, what="snapshot"):
        return self.wait_for(lambda f: f["type"] == "snapshot" and predicate(f["state"]), timeout, what)

    def ready(self, timeout=10):
        hello = self.next_frame(timeout)
        assert hello["type"] == "hello", hello
        return self.snapshot(lambda s: s["connection"]["phase"] in ("ready", "error"), timeout)

    def send(self, message):
        line = message if isinstance(message, (bytes, str)) else json.dumps(message)
        if isinstance(line, str):
            line = line.encode()
        self.process.stdin.write(line + (b"" if line.endswith(b"\n") else b"\n"))
        self.process.stdin.flush()

    def request(self, kind, request_id, timeout=20, **values):
        self.send(dict({"v": 2, "type": kind, "id": request_id}, **values))
        return self.wait_for(
            lambda f: f["type"] in ("result", "fatal") and f.get("id", request_id) == request_id,
            timeout,
            f"result {request_id}",
        )

    def action(self, name, request_id, args=None, timeout=20):
        return self.request("action", request_id, timeout=timeout, action=name, args={} if args is None else args)

    def latest_state(self):
        for frame in reversed(self.frames):
            if frame["type"] == "snapshot":
                return frame["state"]
        return None

    def calls(self):
        return [json.loads(line) for line in self.calls_path.read_text().splitlines()]

    def finish(self, timeout=10):
        try:
            self.process.stdin.close()
        except BrokenPipeError:
            pass
        code = self.process.wait(timeout=timeout)
        # stderr is complete only once its reader has seen EOF.
        self.stderr_reader.join(timeout=timeout)
        while True:
            try:
                _, line = self.lines.get(timeout=2)
            except queue.Empty:
                break
            if line is None:
                break
            self.raw = getattr(self, "raw", b"") + line
            self.frames.append(json.loads(line))
        return code

    def close(self):
        if self.process and self.process.poll() is None:
            self.process.kill()
            self.process.wait(timeout=5)
        for stream in (self.process.stdin, self.process.stdout, self.process.stderr) if self.process else ():
            try:
                stream.close()
            except Exception:
                pass
        finish_unit(self.unit_process)
        self.syncthing.close()
        self.temp.cleanup()
