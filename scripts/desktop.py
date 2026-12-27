#!/usr/bin/env python3
"""Run this checkout's Gmux on a private, invisible desktop and drive it from a shell.

Each checkout has one desktop with its own compositor, D-Bus, clipboard, settings,
home, and daemon. It keeps running between commands until `stop`, until Gmux exits,
or until it has been idle for a while. Coordinates are screenshot pixels.
"""
import argparse
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import select
import shutil
import signal
import socket
import stat
import subprocess
import sys
import time

from cargo_build import ROOT, build_artifacts
from cargo_test_support import ARTIFACT_ENV

# /tmp keeps socket paths short, and does not depend on the caller's environment.
DIRECTORY = Path(f"/tmp/gmux-desktop-{os.getuid()}-{hashlib.sha256(os.fsencode(ROOT)).hexdigest()[:10]}")
CONTROL = DIRECTORY / "control"
# The checkout's path may contain characters that separate entries in LD_PRELOAD.
PRELOAD = DIRECTORY / "bounds.so"
ARTIFACTS = ROOT / "artifacts/desktop"
LOG = ARTIFACTS / "desktop.log"
ENDED = ARTIFACTS / "ended"
# Every process of the desktop inherits this, so cleanup can find all of them.
MARKER = "GMUX_DESKTOP"
SUPERVISOR = "GMUX_DESKTOP_SUPERVISOR"
# Nothing else of the caller's environment reaches the desktop.
INHERITED = re.compile(r"PATH|USER|LOGNAME|CARGO_HOME|RUSTUP_HOME|LD_LIBRARY_PATH")
GRAPHICS = re.compile(r"GSK_RENDERER|GMUX_TEST_REFRESH_RATE|(LIBGL|MESA|GALLIUM|VK|EGL|__EGL|__GLX)_\w+")
MODIFIERS = {"ctrl": "Control_L", "control": "Control_L", "shift": "Shift_L", "alt": "Alt_L", "super": "Super_L"}
KEYS = {"enter": "Return", "esc": "Escape", "backspace": "BackSpace", "pageup": "Page_Up", "pagedown": "Page_Down",
        **{name.lower(): name for name in ("Return", "Escape", "Tab", "Delete", "Insert", "Home", "End",
                                           "Up", "Down", "Left", "Right", "Menu", *(f"F{n}" for n in range(1, 13)))}}


class DesktopError(Exception):
    """A problem to report without a traceback."""


# Lifetime. The supervisor process holds the lock and outlives everything else on
# the desktop. If it is killed, the session process cleans up instead; if both are,
# the next command does.

def open_lock():
    ARTIFACTS.mkdir(parents=True, exist_ok=True)
    return (ARTIFACTS / "lock").open("a")


def try_lock(lock, timeout=0):
    deadline = time.monotonic() + timeout
    while True:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return True
        except BlockingIOError:
            if time.monotonic() >= deadline:
                return False
            time.sleep(0.05)


def desktop_processes():
    marker = f"{MARKER}={DIRECTORY}".encode()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        try:
            # The descriptor pins the process, so a reused ID is never signalled.
            descriptor = os.pidfd_open(int(entry.name))
        except OSError:
            continue
        try:
            if marker in (entry / "environ").read_bytes().split(b"\0"):
                yield descriptor
        except OSError:
            pass
        finally:
            os.close(descriptor)


def directory_exists():
    """Return whether the desktop has files, refusing any that someone else put there."""
    try:
        status = DIRECTORY.lstat()
    except FileNotFoundError:
        return False
    if not stat.S_ISDIR(status.st_mode) or status.st_uid != os.getuid():
        raise DesktopError(f"Not using {DIRECTORY}: it is not a directory of yours. Remove it.")
    return True


def destroy():
    """Kill whatever is left of the desktop and remove its files."""
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        found = False
        for descriptor in desktop_processes():
            found = True
            try:
                signal.pidfd_send_signal(descriptor, signal.SIGKILL)
            except ProcessLookupError:
                pass
        if not found:
            break
        time.sleep(0.02)
    while directory_exists():
        try:
            # Tools leave read-only directories in the desktop's home, such as module caches.
            for parent, names, _ in os.walk(DIRECTORY):
                for path in (Path(parent, name) for name in names):
                    if not path.is_symlink():
                        path.chmod(0o700)
            shutil.rmtree(DIRECTORY)
        except FileNotFoundError:
            pass  # Another command is removing it too.


def ended(reason):
    try:
        ENDED.write_text(reason + "\n")
    except OSError:
        pass  # The checkout may have been removed, which must not prevent cleanup.


def log_tail(lines=25):
    return "\n".join(LOG.read_text(errors="replace").splitlines()[-lines:])


class NotRunning(DesktopError):
    pass


NOT_RUNNING = "No desktop is running for this checkout."


def request(command, *, timeout=60, **parameters):
    """Send a command to the running desktop and return its result."""
    if not directory_exists():
        raise NotRunning(NOT_RUNNING)
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(timeout)
        try:
            connection.connect(str(CONTROL))
        except (FileNotFoundError, ConnectionRefusedError):
            raise NotRunning(NOT_RUNNING) from None
        try:
            connection.sendall(json.dumps([command, parameters]).encode() + b"\n")
            line = connection.makefile("rb").readline()
        except TimeoutError:
            raise DesktopError(f"The desktop did not answer; see {LOG}, or stop it.") from None
        except ConnectionError:
            line = b""
    if not line:
        raise DesktopError(f"The desktop ended during the command; see {LOG}")
    reply = json.loads(line)
    if "error" in reply:
        raise DesktopError(reply["error"])
    return reply["result"]


def ask(command, **parameters):
    """Send a command, explaining why there is no desktop if so."""
    try:
        return request(command, **parameters)
    except NotRunning as error:
        with open_lock() as lock:
            if not try_lock(lock):
                raise DesktopError("The desktop is still starting or stopping; try again shortly.") from None
            destroy()
        reason = " The last one ended: " + ENDED.read_text().strip() if ENDED.exists() else ""
        raise DesktopError(f"{error}{reason}\nRun scripts/desktop.py start.") from None


def running_config():
    try:
        return request("status")
    except NotRunning:
        return None


def stop():
    try:
        running = request("stop", timeout=10)
        grace = 20
    except NotRunning:
        running, grace = False, 0
    except DesktopError:
        running, grace = True, 0  # It is stuck, so it gets killed below.
    with open_lock() as lock:
        if not try_lock(lock, timeout=grace):
            running = True
            destroy()
            if not try_lock(lock, timeout=5):
                raise DesktopError("Another command is starting a desktop; try again shortly.")
        destroy()
    return running


# Commands

def start_command(args):
    try:
        import gi
        for name, version in (("Atspi", "2.0"), ("Gdk", "4.0"), ("Gst", "1.0"), ("GstVideo", "1.0")):
            gi.require_version(name, version)
    except (ImportError, ValueError) as error:
        raise DesktopError(f"{error}. See Native prerequisites in docs/testing.md.") from None
    for command in ("cc", "pkg-config"):
        if not shutil.which(command):
            raise DesktopError(f"Starting a desktop requires {command}; see Native prerequisites in docs/testing.md.")
    # The check runner provides its own build, which other suites may be using.
    if recorded := os.environ.get(ARTIFACT_ENV):
        artifacts = json.loads(recorded)
    else:
        if not os.environ.get("GHOSTTY_PREFIX"):
            subprocess.run([ROOT / "scripts/bootstrap-ghostty.sh"], check=True, stdout=sys.stderr)
        artifacts = build_artifacts()
    bounds = build_bounds()
    build = build_stamp(artifacts, [bounds, __file__])
    current = running_config()
    size = args.size or (current or {}).get("size", "1280x960")
    appearance = args.appearance or (current or {}).get("appearance", "system")
    idle_minutes = args.idle_minutes if args.idle_minutes is not None else (current or {}).get("idle_minutes", 60)
    graphics = {name: value for name, value in os.environ.items() if GRAPHICS.fullmatch(name)}
    config = dict(size=size, appearance=appearance, idle_minutes=idle_minutes, build=build, graphics=graphics)
    if current and all(current[name] == value for name, value in config.items()):
        print("Already running this build.")
        print_usage()
        return
    if current:
        print("Replacing the running desktop.")
        stop()
    with open_lock() as lock:
        if not try_lock(lock):
            raise DesktopError("Another command is starting or stopping the desktop; try again shortly.")
        destroy()
        ENDED.unlink(missing_ok=True)
        DIRECTORY.mkdir(mode=0o700)
        PRELOAD.symlink_to(bounds)
        env = {name: value for name, value in os.environ.items() if INHERITED.fullmatch(name)}
        env.update(graphics)
        env.update({MARKER: str(DIRECTORY), "TMPDIR": str(DIRECTORY), "GMUX_TEST_MONITOR_SIZE": size,
                    ARTIFACT_ENV: json.dumps(artifacts)})
        with LOG.open("w") as log:
            supervisor = subprocess.Popen(
                [sys.executable, "-u", __file__, "_session", json.dumps(config)], env=env, cwd=ROOT,
                stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True,
                pass_fds=[lock.fileno()])  # The supervisor keeps the lock once this command exits.
        try:
            deadline = time.monotonic() + 60
            while running_config() is None:
                if supervisor.poll() is not None:
                    raise DesktopError(f"The desktop did not start. From {LOG}:\n{log_tail()}")
                if time.monotonic() >= deadline:
                    raise DesktopError(f"The desktop was not ready within a minute. From {LOG}:\n{log_tail()}")
                time.sleep(0.05)
        except BaseException:
            destroy()
            raise
    print("Gmux is running on a private desktop.")
    print_usage()


def print_usage():
    print("""Next, for example:
  scripts/desktop.py screenshot artifacts/desktop/shot.png
  scripts/desktop.py inspect
  scripts/desktop.py click --name "Main Menu"
  scripts/desktop.py type "echo hello" && scripts/desktop.py key enter
  scripts/desktop.py exec gmux list
  scripts/desktop.py stop""")


def exec_command(args):
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        raise DesktopError("Give a command to run, such as: exec gmux list")
    env = ask("environment")
    if "TERM" in os.environ:
        env["TERM"] = os.environ["TERM"]
    try:
        os.execvpe(command[0], command, env)
    except OSError as error:
        raise DesktopError(f"{command[0]}: {error.strerror}") from None


def inspect_command(args):
    result = ask("inspect", everything=args.all)
    if args.json:
        print(json.dumps(result, indent=1))
        return
    if result["note"]:
        print(result["note"])
    for item in result["elements"]:
        print(" ".join(["  " * item["depth"] + describe(item), *item["states"]]))


def describe(item):
    text = f' text={json.dumps(item["text"], ensure_ascii=False)}' if item["text"] else ""
    x, y, width, height = item["bounds"]
    return f'{item["role"]} {json.dumps(item["name"], ensure_ascii=False)}{text} @{x},{y} {width}x{height}'


def build_bounds():
    library = ARTIFACTS / "desktop-bounds.so"
    library.parent.mkdir(parents=True, exist_ok=True)
    flags = subprocess.run(["pkg-config", "--cflags", "--libs", "gtk4"], check=True,
                           stdout=subprocess.PIPE, text=True).stdout.split()
    # A running Gmux has the old file mapped, so replace it instead of rewriting it.
    fresh = library.with_suffix(f".{os.getpid()}")
    subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-Wall", "-Werror", ROOT / "scripts/desktop-bounds.c",
                    "-o", fresh, *flags, "-lm"], check=True)
    fresh.rename(library)
    return library


def build_stamp(artifacts, support):
    stamps = [hashlib.sha256(Path(path).read_bytes()).hexdigest() for path in support]
    for name in ("gmux", "gmux-gtk"):
        status = os.stat(artifacts[f"debug/bin/{name}"])
        stamps.append([status.st_ino, status.st_mtime_ns, status.st_size])
    return stamps


# The session process, inside the private Wayland session.

class Session:
    def __init__(self, config, native, fixture, app):
        self.config, self.native, self.fixture, self.app = config, native, fixture, app
        self.size = tuple(map(int, config["size"].split("x")))
        self.released = 0.0

    def status(self):
        return self.config

    def environment(self):
        return self.fixture.env

    def settle(self, quiet=0.2, limit=1.5):
        """Let the reaction to input and its animations finish."""
        deadline = time.monotonic() + limit
        while time.monotonic() < deadline:
            latest = self.native.latest_frame
            if self.native.frame(timeout=quiet, fresh=False) is latest:
                return

    def screenshot(self, path):
        from gi.repository import Gdk, GLib
        self.settle()
        frame = self.native.latest_frame
        texture = Gdk.MemoryTexture.new(frame.width, frame.height, Gdk.MemoryFormat.R8G8B8A8,
                                        GLib.Bytes.new(frame.data), frame.stride)
        Path(path).parent.mkdir(parents=True, exist_ok=True)
        if not texture.save_to_png(path):
            raise DesktopError(f"Could not write {path}")
        return path

    @contextmanager
    def held(self, modifiers):
        pressed = []
        try:
            for modifier in modifiers:
                keysym = self.keysym(modifier)
                self.native.key(keysym, True)
                pressed.append(keysym)
            yield
        finally:
            for keysym in reversed(pressed):
                self.native.key(keysym, False)

    @staticmethod
    def keysym(name):
        from gi.repository import Gdk
        if len(name) == 1:
            if not " " <= name <= "~":
                raise DesktopError(f"The desktop's US keyboard has no {name!r}. Send it with: exec gmux send")
            return ord(name)
        known = MODIFIERS.get(name.lower()) or KEYS.get(name.lower()) or name
        keysym = Gdk.keyval_from_name(known)
        # The compositor silently ignores keys that its keyboard does not have.
        if known not in {*MODIFIERS.values(), *KEYS.values()} and not ord(" ") <= keysym <= ord("~"):
            raise DesktopError(f"The desktop's keyboard has no key {name!r}; use a character, a name such as plus, or: "
                               + ", ".join([*MODIFIERS, *KEYS]))
        return keysym

    def key(self, combinations):
        parsed = []
        for combination in combinations:
            *modifiers, name = combination.split("+") if combination != "+" else ["+"]
            if unknown := [modifier for modifier in modifiers if modifier.lower() not in MODIFIERS]:
                raise DesktopError(f"{unknown[0]!r} is not a modifier; use {', '.join(MODIFIERS)}, and plus for the + key.")
            parsed.append((modifiers, self.keysym(name)))
        for modifiers, keysym in parsed:
            with self.held(modifiers):
                self.native.tap(keysym)
        self.settle()

    def type(self, text):
        keysyms = [self.keysym({"\n": "enter", "\t": "tab"}.get(char, char)) for char in text]
        for keysym in keysyms:
            self.native.tap(keysym)
        self.settle()

    def point(self, x, y):
        if not (0 <= x < self.size[0] and 0 <= y < self.size[1]):
            raise DesktopError(f"{x:g},{y:g} is outside the {self.config['size']} desktop.")
        self.native.move(x, y)
        time.sleep(0.05)

    def move(self, x, y):
        self.point(x, y)
        self.settle()

    def separate_click(self):
        """Wait until a press cannot continue an earlier command's click as a double click."""
        # GTK's default double-click time is 0.4 seconds.
        time.sleep(max(0, self.released + 0.5 - time.monotonic()))

    def click(self, x, y, name, role, button, count, hold):
        target = None
        if name is not None or role is not None:
            target = self.find(name, role)
            if "covered" in target["states"]:
                raise DesktopError(f"{describe(target)} is covered or scrolled out of view, so a click would miss it. "
                                   "Close what covers it, or scroll to it.")
            left, top, width, height = target["bounds"]
            x, y = left + width / 2, top + height / 2
        with self.held(hold):
            self.point(x, y)
            self.separate_click()
            for _ in range(count):
                self.native.button(True, button)
                self.native.button(False, button)
            self.released = time.monotonic()
        self.settle()
        return target

    def drag(self, x1, y1, x2, y2, button, hold):
        with self.held(hold):
            self.point(x1, y1)
            self.separate_click()
            self.native.button(True, button)
            try:
                for step in range(1, 11):
                    self.point(x1 + (x2 - x1) * step / 10, y1 + (y2 - y1) * step / 10)
            finally:
                self.native.button(False, button)
                self.released = time.monotonic()
        self.settle()

    def scroll(self, x, y, steps, horizontal, hold):
        from wayland_test_support import REMOTE
        with self.held(hold):
            self.point(x, y)
            for _ in range(abs(steps)):
                self.native.call(REMOTE, self.native.remote, REMOTE + ".Session", "NotifyPointerAxisDiscrete",
                                 "(ui)", (int(horizontal), 1 if steps > 0 else -1))
        self.settle()

    def window(self):
        """Return Gmux's active window and why its coordinates cannot be used, if so."""
        from gi.repository import Atspi
        desktop = Atspi.get_desktop(0)
        desktop.clear_cache()
        applications = [desktop.get_child_at_index(index) for index in range(desktop.get_child_count())]
        for application in filter(None, applications):
            if application.get_process_id() != self.app.pid:
                continue
            application.clear_cache()
            for index in range(application.get_child_count()):
                window = application.get_child_at_index(index)
                if window and window.get_state_set().contains(Atspi.StateType.ACTIVE):
                    extents = Atspi.Component.get_extents(window.get_component_iface(), Atspi.CoordType.PARENT)
                    return window, (abs(extents.width), extents.height) == self.size
        raise DesktopError("Gmux has no active window. Click one in a screenshot, or press alt+tab.")

    def elements(self, window):
        """Yield the visible elements of a window in tree order."""
        from gi.repository import Atspi
        states = ("FOCUSED", "CHECKED", "PRESSED", "SELECTED", "EXPANDED", "EDITABLE")

        def visit(element, depth):
            element.clear_cache()
            state = element.get_state_set()
            if not state.contains(Atspi.StateType.SHOWING):
                return
            role = element.get_role_name()
            text = ""
            if state.contains(Atspi.StateType.EDITABLE) and role != "terminal" and element.get_text_iface():
                text = Atspi.Text.get_text(element.get_text_iface(), 0, -1)
            component = element.get_component_iface()
            # desktop-bounds.c makes these window coordinates.
            extents = component and Atspi.Component.get_extents(component, Atspi.CoordType.PARENT)
            covered = extents and extents.width < 0  # Also from desktop-bounds.c.
            yield dict(role=role, name=element.get_name() or element.get_description() or "", text=text,
                       states=[name.lower() for name in states if state.contains(getattr(Atspi.StateType, name))]
                       + ([] if state.contains(Atspi.StateType.SENSITIVE) else ["disabled"])
                       + (["covered"] if covered else []),
                       bounds=[extents.x, extents.y, abs(extents.width), extents.height] if extents else [0, 0, 0, 0],
                       depth=depth)
            for index in range(element.get_child_count()):
                if child := element.get_child_at_index(index):
                    yield from visit(child, depth + 1)

        return visit(window, 0)

    def inspect(self, everything):
        window, positioned = self.window()
        elements = []
        ancestors = []  # Listed elements around the current one, with their depths in the full tree.
        for item in self.elements(window):
            while ancestors and ancestors[-1][0] >= item["depth"]:
                ancestors.pop()
            repeated = item["role"] == "label" and ancestors and ancestors[-1][1] == item["name"]
            notable = item["name"] or item["text"] or set(item["states"]) - {"covered"}
            if everything or (notable and not repeated):
                ancestors.append((item["depth"], item["name"]))
                elements.append(dict(item, depth=len(ancestors) - 1))
        return dict(elements=elements, note="" if positioned else FLOATING)

    def find(self, name, role):
        window, positioned = self.window()
        if not positioned:
            raise DesktopError(FLOATING)
        elements = list(self.elements(window))
        matches, inside = [], None
        for item in elements:
            if inside is not None and item["depth"] > inside:
                continue  # A button's label is not another match.
            inside = None
            if (name is None or item["name"].lower() == name.lower()) and (role is None or item["role"] == role):
                matches.append(item)
                inside = item["depth"]
        # A tooltip repeats its button's name, and a dialog can repeat one behind it.
        matches = [item for item in matches if "covered" not in item["states"]] or matches
        if len(matches) != 1:
            wanted = " ".join(filter(None, [role, name and json.dumps(name)]))
            if matches:
                raise DesktopError(f"{len(matches)} elements match {wanted}. Narrow it with --name and --role, or click a position:\n"
                                   + "\n".join(map(describe, matches)))
            raise DesktopError(f"No visible element matches {wanted}; run inspect to list them.")
        return matches[0]


FLOATING = ("The active window does not fill the desktop, so its position is unknown. Positions are relative to "
            "the window. Press super+up to maximize it, or use screenshot coordinates.")


def serve(config):
    from gi.repository import GLib
    from cargo_test_support import cargo_binary
    from test_support import AccessibilityFixture, AppFixture, create_tab_when_connected, wait_for
    from wayland_test_support import WaylandInput

    width, height = map(int, config["size"].split("x"))
    binaries = cargo_binary("gmux").parent
    env = dict(SHELL=shutil.which("bash"), GTK_A11Y="atspi", GTK_IM_MODULE="simple",
               PATH=f"{binaries}:{os.environ.get('PATH', os.defpath)}")
    supervisor = os.pidfd_open(int(os.environ[SUPERVISOR]))
    with WaylandInput() as native, AccessibilityFixture(), \
            AppFixture(dict(appearance=config["appearance"]), prefix="app-", env=env) as fixture:
        # Set this through env, so that nothing but Gmux itself loads the library.
        app = fixture.start_app("/usr/bin/env", f"LD_PRELOAD={PRELOAD}", cargo_binary("gmux-gtk"),
                                stdout=sys.stdout, stderr=sys.stdout)
        create_tab_when_connected(fixture.env["GMUX_SOCKET"])
        wait_for(lambda: fixture.rpc("renderer-info")["window_active"], message="The window did not become active")
        session = Session(config, native, fixture, app)
        # Mutter leaves the window translucent if its opening animation is interrupted.
        session.settle()
        # Accessibility reports positions within a window. Filling the monitor makes
        # them positions on the desktop too.
        session.key(["super+up"])
        wait_for(lambda: fixture.rpc("renderer-info")["window_size"] == [width, height],
                 message="The window did not fill the desktop")
        with socket.socket(socket.AF_UNIX) as server:
            server.bind(str(CONTROL))
            CONTROL.chmod(0o600)
            server.listen()
            last_used = time.monotonic()
            context = GLib.MainContext.default()
            while True:
                while context.pending():
                    context.iteration(False)
                ready = select.select([server, supervisor], [], [], 0.2)[0]
                if supervisor in ready:
                    # Nothing else is left to clean up after this process.
                    ended("Its supervisor process was killed.")
                    destroy()
                    os._exit(1)
                if app.poll() is not None:
                    status = app.returncode
                    how = signal.Signals(-status).name if status < 0 else f"status {status}"
                    return ended(f"Gmux exited with {how}; see {LOG}")
                if config["idle_minutes"] and time.monotonic() - last_used > config["idle_minutes"] * 60:
                    return ended(f"It was idle for {config['idle_minutes']:g} minutes.")
                if server in ready:
                    connection = server.accept()[0]
                    with connection:
                        if answer(session, connection):
                            return ended("It was stopped.")
                    last_used = time.monotonic()


def answer(session, connection):
    """Handle one command. Return whether it was a request to stop."""
    connection.settimeout(5)
    try:
        line = connection.makefile("rb").readline()
        if not line:
            return False
        command, parameters = json.loads(line)
        try:
            reply = dict(result=True if command == "stop" else getattr(session, command)(**parameters))
        except Exception as error:  # A command that fails must not end the desktop.
            reply = dict(error=getattr(error, "message", None) or str(error) or type(error).__name__)
        connection.sendall(json.dumps(reply).encode() + b"\n")
    except OSError:
        return False  # The command was interrupted.
    return command == "stop"


def session_main(config):
    if os.environ.get("GMUX_WAYLAND_TEST") == "1":
        serve(config)
        return
    from wayland_test_support import ensure_wayland_session
    os.environ[SUPERVISOR] = str(os.getpid())
    try:
        ensure_wayland_session()
    finally:
        if not ENDED.exists():
            ended(f"Its session process failed or was killed; see {LOG}")
        destroy()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="action", required=True, metavar="COMMAND")

    def add(name, help, **defaults):
        command = commands.add_parser(name, help=help, description=help)
        command.set_defaults(**defaults)
        return command

    def size(value):
        match = re.fullmatch(r"(\d+)x(\d+)", value)
        # Gmux's window cannot be smaller than this.
        if not match or not (360 <= int(match[1]) <= 4096 and 280 <= int(match[2]) <= 4096):
            raise argparse.ArgumentTypeError("use WIDTHxHEIGHT, from 360x280 to 4096x4096")
        return value

    def minutes(value):
        if not float(value) >= 0:
            raise argparse.ArgumentTypeError("use 0 or more")
        return float(value)

    def modifiers(value):
        names = value.lower().split("+")
        if not set(names) <= MODIFIERS.keys():
            raise argparse.ArgumentTypeError(f"use {', '.join(MODIFIERS)}, joined by +")
        return names

    start = add("start", "Build this checkout and start Gmux, or restart it after a rebuild")
    start.add_argument("--size", type=size, help="Desktop size, which the window fills (default: 1280x960)")
    start.add_argument("--appearance", choices=["system", "light", "dark"])
    start.add_argument("--idle-minutes", type=minutes, help="Stop after this long unused; 0 never does (default: 60)")
    add("stop", "Stop Gmux and remove everything belonging to the desktop")
    add("status", "Show whether the desktop is running")
    add("screenshot", "Save the composited desktop as a PNG").add_argument("path")
    inspect = add("inspect", "List visible elements of the active window: role, name, position, size, and state")
    inspect.add_argument("--all", action="store_true", help="Include unnamed containers and repeated labels")
    inspect.add_argument("--json", action="store_true")

    buttons = {"left": 272, "right": 273, "middle": 274}

    def pointer(name, help, *coordinates, button=False):
        command = add(name, help)
        for coordinate in coordinates:
            command.add_argument(coordinate, type=float)
        if button:
            command.add_argument("--button", choices=buttons, default="left")
        command.add_argument("--hold", type=modifiers, default=[], metavar="MODIFIERS", help="Such as ctrl+shift")
        return command

    click = pointer("click", "Click a position, or the element with a name or role", button=True)
    click.add_argument("position", type=float, nargs="*", metavar="X Y")
    click.add_argument("--name", help="Accessible name, ignoring case")
    click.add_argument("--role", help="Accessible role, as listed by inspect")
    click.add_argument("--count", type=int, choices=[1, 2, 3], default=1)
    move = add("move", "Move the pointer")
    move.add_argument("x", type=float)
    move.add_argument("y", type=float)
    pointer("drag", "Drag from one position to another", "x1", "y1", "x2", "y2", button=True)
    scroll = pointer("scroll", "Turn the wheel at a position", "x", "y")
    scroll.add_argument("steps", type=int, help="Wheel steps; negative scrolls up or left")
    scroll.add_argument("--horizontal", action="store_true")
    add("type", "Type text on a US keyboard").add_argument("text")
    key = add("key", "Press key combinations in turn, such as ctrl+shift+t")
    key.add_argument("combinations", nargs="+")
    command = add("exec", "Run a command against the desktop; gmux and gmux-gtk are this checkout's")
    command.add_argument("command", nargs=argparse.REMAINDER)

    args = parser.parse_args()
    if args.action == "start":
        start_command(args)
    elif args.action == "stop":
        print("Stopped." if stop() else "No desktop was running.")
    elif args.action == "status":
        result = ask("status")
        print(f"Running at {result['size']} with {result['appearance']} appearance. Log: {LOG}")
    elif args.action == "exec":
        exec_command(args)
    elif args.action == "inspect":
        inspect_command(args)
    elif args.action == "screenshot":
        print(ask("screenshot", path=os.path.abspath(args.path)))
    else:
        parameters = {name: value for name, value in vars(args).items() if name != "action"}
        if "button" in parameters:
            parameters["button"] = buttons[args.button]
        if args.action == "click":
            position = parameters.pop("position")
            by_element = args.name is not None or args.role is not None
            if len(position) != (0 if by_element else 2):
                click.error("give X and Y, or --name and/or --role")
            parameters["x"], parameters["y"] = position or (None, None)
        if target := ask(args.action, **parameters):
            print("Clicked " + describe(target))


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["_session"]:
            session_main(json.loads(sys.argv[2]))
        else:
            main()
    except DesktopError as failure:
        raise SystemExit(f"desktop.py: {failure}") from None
    except subprocess.CalledProcessError as failure:
        raise SystemExit(failure.returncode) from None
