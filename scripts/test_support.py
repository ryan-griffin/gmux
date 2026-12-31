"""Shared socket calls, waits, accessibility traversal, and private app fixtures."""
from base64 import b64encode
import json
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import platform
import socket
import subprocess
import tempfile
import threading
import time

from daemon_test_support import stop_daemon


def in_deleted_directory(path, *command):
    """Return a command that runs from a directory that no longer exists."""
    return ["/bin/sh", "-c", 'mkdir "$0" && cd "$0" && rmdir "$0" && exec "$@"', str(path), *map(str, command)]


def directory_value(path):
    raw = os.fsencode(path)
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        return {"unix_base64": b64encode(raw).decode("ascii")}


def native_check(name, *flags):
    root = Path(__file__).resolve().parent.parent
    prefix = Path(os.environ.get("GHOSTTY_PREFIX", root / ".deps/ghostty"))
    check = root / "artifacts" / name
    check.parent.mkdir(exist_ok=True)
    subprocess.run(["cc", "-O2", "-std=c11", *flags, f"-I{prefix}/include",
                    root / "scripts" / f"{name}.c", f"-L{prefix}/lib", f"-Wl,-rpath,{prefix}/lib",
                    "-lghostty-vt", "-o", check], check=True)
    subprocess.run([check], check=True)


def rpc(socket_path, method, /, *, timeout=21, check=True, client=True, env=None, **params):
    if client and env is not None and method in {"connection-list", "connection-add", "connection-edit", "connection-remove", "_connection-call"}:
        from cargo_test_support import cargo_binary
        result = subprocess.run([str(cargo_binary("gmux")), "rpc", json.dumps(dict(method=method, **params))],
                                env=env, capture_output=True, text=True, timeout=timeout)
        reply = json.loads(result.stdout) if result.returncode == 0 else {"error": result.stderr.strip().removeprefix("Error: ")}
        if check:
            assert "error" not in reply, reply
        return reply
    client_methods = {"new", "split", "close", "close-tab", "rename", "reset-name", "list", "read", "links", "send", "key",
        "workspace-add", "workspace-edit", "workspace-remove", "move", "focus", "filter", "windows", "new-window",
        "detach", "renderer-info", "search-tabs", "screenshot", "resize", "action", "_state", "_command"}
    ui = Path(str(socket_path) + ".ui")
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(timeout)
        if client and method in client_methods:
            try:
                connection.connect(str(ui))
            except (FileNotFoundError, ConnectionRefusedError):
                connection.connect(str(socket_path))
        else:
            connection.connect(str(socket_path))
        connection.sendall((json.dumps(dict(method=method, **params)) + "\n").encode())
        result = json.loads(connection.makefile("rb").readline())
    if check:
        assert "error" not in result, result
    return result


def wait_for(predicate, timeout=12, *, context=None, exceptions=(OSError,), message="Test did not reach the expected state"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if context is not None:
            while context.pending():
                context.iteration(False)
        try:
            if result := predicate():
                return result
        except exceptions:
            pass
        time.sleep(0.025)
    raise AssertionError(message)


def assert_stays(predicate, duration, *, message):
    """Observe a condition for a bounded interval, including delayed updates."""
    deadline = time.monotonic() + duration
    while True:
        assert predicate(), message
        if time.monotonic() >= deadline:
            return
        time.sleep(0.025)


def create_tab_when_connected(socket_path, **params):
    """Wait for client setup, which finishes after its daemon-side attachment."""
    def create():
        result = rpc(socket_path, "new", check=False, **params)
        if "error" in result:
            assert "disconnected or connecting" in result["error"], result
            return None
        return result

    return wait_for(create, exceptions=(), message="The client did not finish connecting")


def descendants(element):
    element.clear_cache()
    yield element
    for index in range(element.get_child_count()):
        child = element.get_child_at_index(index)
        if child:
            yield from descendants(child)


def showing_objects(pid):
    """Return a process's accessible objects that are visible on screen."""
    from gi.repository import Atspi
    return [obj for obj in descendants(Atspi.get_desktop(0))
            if obj.get_process_id() == pid and obj.get_state_set().contains(Atspi.StateType.SHOWING)]


def cpu_model():
    return next((line.partition(":")[2].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                 if line.startswith("model name")), platform.machine())


def process_status(pid):
    return dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())


def memory_kib(pid):
    status = process_status(pid)
    return {name: int(status[name].split()[0]) for name in ("VmRSS", "VmHWM")}


def cpu_ticks(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


def stop_process(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=8)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=8)


@contextmanager
def scenario(name):
    print(f"Running: {name}", flush=True)
    try:
        yield
    except Exception:
        print(f"FAIL: {name}", flush=True)
        raise
    print(f"PASS: {name}", flush=True)


@contextmanager
def delayed_saves(fixture):
    """Hold the execution lock behind a rename, so that later layout changes wait for its save."""
    with (fixture.config / ".execution.json.lock").open("a") as lock, socket.socket(socket.AF_UNIX) as connection:
        fcntl.flock(lock, fcntl.LOCK_EX)
        tab = fixture.rpc("list", client=False)["tabs"][-1]["id"]
        name = f"Waiting {time.monotonic_ns()}"
        connection.settimeout(8)
        connection.connect(fixture.env["GMUX_SOCKET"])
        connection.sendall((json.dumps(dict(method="rename", tab=tab, name=name)) + "\n").encode())
        wait_for(lambda: any(t["name"] == name for t in fixture.rpc("list", client=False)["tabs"]))
        yield
        fcntl.flock(lock, fcntl.LOCK_UN)
        assert json.loads(connection.makefile("rb").readline())["ok"]


def wait_accessible(predicate, timeout=12, **kwargs):
    from gi.repository import GLib
    return wait_for(predicate, timeout, context=GLib.MainContext.default(),
                    exceptions=(OSError, GLib.Error), **kwargs)


class AccessibilityFixture:
    """Activate the registry through the private accessibility bus's service file."""
    def __init__(self):
        self.connection = None
        self.process = None

    def start_service_command(self, address, error):
        from gi.repository import GLib
        # dbus-broker requires systemd even for Exec-only service files. An
        # isolated session has no user manager; use the installed service's
        # command rather than guessing a distribution's lib/libexec location.
        for directory in GLib.get_system_data_dirs():
            service = Path(directory, "dbus-1/accessibility-services/org.a11y.atspi.Registry.service")
            if not service.is_file():
                continue
            settings = GLib.KeyFile()
            settings.load_from_file(str(service), GLib.KeyFileFlags.NONE)
            assert settings.get_string("D-BUS Service", "Name") == "org.a11y.atspi.Registry", service
            _, command = GLib.shell_parse_argv(settings.get_string("D-BUS Service", "Exec"))
            print(f"AT-SPI activation unavailable ({error}); launching {command} from {service}", flush=True)
            self.process = subprocess.Popen(command, env=dict(os.environ, AT_SPI_BUS_ADDRESS=address))
            return
        raise RuntimeError("AT-SPI registry activation failed and its service file was not found in "
                           "XDG_DATA_DIRS. Install the AT-SPI registry service; see docs/testing.md.") from error

    def __enter__(self):
        from gi.repository import Gio, GLib
        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        address = bus.call_sync("org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus", "GetAddress",
            None, GLib.VariantType.new("(s)"), Gio.DBusCallFlags.NONE, 5000, None).unpack()[0]
        self.connection = Gio.DBusConnection.new_for_address_sync(address,
            Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
            None, None)

        def ready():
            if self.process is not None and self.process.poll() is not None:
                raise RuntimeError(f"AT-SPI registry exited with status {self.process.returncode}")
            return self.connection.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                "org.freedesktop.DBus", "NameHasOwner", GLib.Variant("(s)", ("org.a11y.atspi.Registry",)),
                GLib.VariantType.new("(b)"), Gio.DBusCallFlags.NONE, 1000, None).unpack()[0]

        try:
            if not ready():
                try:
                    self.connection.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                        "org.freedesktop.DBus", "StartServiceByName",
                        GLib.Variant("(su)", ("org.a11y.atspi.Registry", 0)),
                        GLib.VariantType.new("(u)"), Gio.DBusCallFlags.NONE, 5000, None)
                except GLib.Error as error:
                    if not error.matches(Gio.dbus_error_quark(), Gio.DBusError.SERVICE_UNKNOWN):
                        raise
                    if not ready():
                        self.start_service_command(address, error)
            wait_accessible(ready, message="Accessibility registry did not acquire its bus name")
        except Exception:
            self.__exit__(None, None, None)
            raise
        return self

    def __exit__(self, *_):
        stop_process(self.process)
        if self.connection is not None:
            self.connection.close_sync(None)


class DelayedViewport:
    """Delay and count the first frontend stream; relay other windows normally."""
    def __init__(self, socket_path, proxy_path, *, observe_request=None):
        self.socket_path = str(socket_path)
        self.proxy_path = str(proxy_path)
        self.observe_request = observe_request
        self.delay = 0
        self.reply_bytes = 0
        self.reply_cell_bytes = 0
        self._reply_prefix = bytearray()
        self._reply_remaining = 0
        self.closed = threading.Event()
        self.forwarding = threading.Event()
        self.forwarding.set()
        self.sockets = []
        self.threads = []

    def _count_reply_cells(self, data):
        """Count cell payloads without retaining terminal text or whole packets."""
        data = memoryview(data)
        while data:
            if self._reply_remaining:
                count = min(len(data), self._reply_remaining)
                self._reply_remaining -= count
                data = data[count:]
                continue
            count = min(len(data), (4 if len(self._reply_prefix) < 4 else 20) - len(self._reply_prefix))
            self._reply_prefix.extend(data[:count])
            data = data[count:]
            if len(self._reply_prefix) < 4:
                continue
            size = int.from_bytes(self._reply_prefix[:4], "little")
            if size == 0:
                self._reply_prefix.clear()
            elif len(self._reply_prefix) == 20:
                header = int.from_bytes(self._reply_prefix[4:8], "little")
                assert 16 <= size <= 64 * 1024 * 1024 and header <= size - 16
                kind = int.from_bytes(self._reply_prefix[8:12], "little")
                if kind == 1:
                    self.reply_cell_bytes += size - 16 - header
                self._reply_remaining = size - 16
                self._reply_prefix.clear()

    def __enter__(self):
        Path(self.proxy_path).symlink_to(self.socket_path)
        Path(self.socket_path + ".ui").symlink_to(self.proxy_path + ".ui")
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(self.proxy_path + ".stream")
        listener.listen()
        self.sockets.append(listener)

        def relay(source, destination, delayed=False, requests=False):
            pending = bytearray()
            try:
                while data := source.recv(65536):
                    if requests and self.observe_request is not None:
                        # Split each chunk once, including large paste requests.
                        # Keep framing local to this frontend's connection.
                        lines = data.split(b'\n')
                        pending.extend(lines[0])
                        for line in lines[1:]:
                            self.observe_request(json.loads(pending))
                            pending = bytearray(line)
                    if delayed:
                        self.reply_bytes += len(data)
                        self._count_reply_cells(data)
                        self.forwarding.wait()
                    if self.closed.wait(self.delay if delayed else 0):
                        return
                    destination.sendall(data)
            except OSError:
                pass  # Closing the fixture interrupts blocked stream operations.
            finally:
                try:
                    destination.shutdown(socket.SHUT_WR)
                except OSError:
                    pass

        def accept():
            delayed = True
            try:
                while not self.closed.is_set():
                    client, _ = listener.accept()
                    backend = socket.socket(socket.AF_UNIX)
                    self.sockets.extend((client, backend))
                    backend.connect(self.socket_path + ".stream")
                    for source, destination, delay, requests in ((client, backend, False, True), (backend, client, delayed, False)):
                        worker = threading.Thread(target=relay, args=(source, destination, delay, requests), daemon=True)
                        self.threads.append(worker)
                        worker.start()
                    delayed = False
            except OSError:
                pass

        worker = threading.Thread(target=accept, daemon=True)
        self.threads.append(worker)
        worker.start()
        return self

    def pause(self):
        self.forwarding.clear()

    def resume(self):
        self.forwarding.set()

    def __exit__(self, *_):
        self.closed.set()
        self.forwarding.set()
        for connection in self.sockets:
            try:
                connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            connection.close()
        for worker in self.threads:
            worker.join(timeout=1)


class AppFixture:
    def __init__(self, settings=None, *, prefix="gmux-test-", shell_script=None, env=None):
        self.directory = tempfile.TemporaryDirectory(prefix=prefix)
        self.path = Path(self.directory.name)
        self.config = self.path / "config/gmux"
        self.config.mkdir(parents=True)
        self.settings_path = self.config / "clients/gtk/settings.json"
        self.settings_path.parent.mkdir(parents=True)
        self.set_settings(settings or {})
        # Shells read startup files and save history here, never in the real home.
        self.home = self.path / "home"
        self.home.mkdir()
        shell = self.path / "shell"
        shell.write_text(shell_script or "#!/bin/sh\nexport PS1=''\nstty -echo\nexec /bin/bash --noprofile --norc -i\n")
        shell.chmod(0o700)
        self.env = dict(os.environ, GMUX_SOCKET=str(self.path / "socket"),
                        HOME=str(self.home), XDG_CONFIG_HOME=str(self.path / "config"), SHELL=str(shell),
                        HISTFILE=str(self.path / "bash_history"))
        self.env.update(env or {})
        self.processes = []

    def set_settings(self, settings):
        self.settings_path.write_text(json.dumps({"local_daemon_enabled": True, **settings}))

    def start(self, binary, *args, **kwargs):
        process = subprocess.Popen([str(binary), *map(str, args)], env=self.env, **kwargs)
        self.processes.append(process)
        return process

    def start_server(self, binary, **kwargs):
        self.rpc("connection-edit", connection="local", remote_access=dict(
            enabled=True, listen_address="127.0.0.1:0", authentication=dict(mode="none")))
        self.start(binary, "serve", **kwargs)
        return wait_for(lambda: self.rpc("status")["bound_address"])

    def start_app(self, binary, *args, **kwargs):
        process = self.start(binary, *args, **kwargs)
        wait_for(lambda: process.poll() is not None or self.rpc("status")["local_clients"],
                 message="Application did not attach to its daemon")
        assert process.poll() is None, "Application exited before attaching to its daemon"
        wait_for(lambda: self.rpc("renderer-info")["gtk"], message="Application did not construct its window")
        if "--directory" in args:
            wait_for(lambda: self.rpc("list")["tabs"], message="Application did not open its initial directory")
        return process

    def stop(self):
        try:
            stop_daemon(self.env["GMUX_SOCKET"])
        finally:
            for process in reversed(self.processes):
                stop_process(process)

    def rpc(self, method, **params):
        return rpc(self.env["GMUX_SOCKET"], method, env=self.env, **params)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        try:
            self.stop()
        finally:
            self.directory.cleanup()
