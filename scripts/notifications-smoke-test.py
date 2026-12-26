#!/usr/bin/env python3
"""Check unread alerts across reconnects and bounded CLI/OSC notification queues.

Run python3 scripts/notifications-smoke-test.py.
Uses private settings, sockets, and shells.
"""
from functools import partial
from test_support import AppFixture, create_tab_when_connected, stop_process, wait_for as shared_wait_for
from pathlib import Path
from cargo_test_support import cargo_binary
from stream_test_support import Client
import time
from concurrent.futures import ThreadPoolExecutor

from wayland_test_support import ensure_wayland_session, wait_for as wait_desktop
from gi.repository import Gio, GLib

ensure_wayland_session()
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
alerts = []


def capture(bus, sender, path, interface, method, params, invocation):
    alerts.append(params.unpack()[2])
    invocation.return_value(None)


interface = Gio.DBusNodeInfo.new_for_xml("""
<node><interface name="org.gtk.Notifications">
  <method name="AddNotification">
    <arg type="s"/><arg type="s"/><arg type="a{sv}"/>
  </method>
</interface></node>""")
bus.register_object("/org/gtk/Notifications", interface.interfaces[0], capture)
name = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                     "RequestName", GLib.Variant("(su)", ("org.gtk.Notifications", 4)),
                     None, Gio.DBusCallFlags.NONE, 3000)
assert name.unpack() == (1,)


root = Path(__file__).resolve().parent.parent
artifacts = root / "artifacts"
artifacts.mkdir(exist_ok=True)


wait_for = partial(shared_wait_for, exceptions=(OSError, ValueError, KeyError))


with AppFixture(dict(desktop_notifications=True), prefix="gmux-notifications-",
                env=dict(GTK_A11Y="none", GNOTIFICATION_BACKEND="gtk")) as fixture:
    temp, env, rpc = fixture.path, fixture.env, fixture.rpc
    app = None
    stream = None
    with (artifacts / "notifications-smoke.log").open("w") as log:
        def tab(identifier):
            return next(tab for tab in rpc("list")["tabs"] if tab["id"] == identifier)

        def start():
            global app
            app = fixture.start(cargo_binary("gmux-gtk"), stdout=log, stderr=log)
            wait_for(lambda: rpc("status")["local_clients"])
            wait_for(lambda: rpc("renderer-info")["gtk"])
            expected = {tab["id"] for tab in rpc("list", client=False)["tabs"]}
            wait_for(lambda: expected <= {tab["id"] for tab in rpc("list")["tabs"] if tab["connected"]})

        def detach():
            global app
            rpc("detach")
            assert app.wait(timeout=8) == 0
            app = None
            wait_for(lambda: not rpc("status")["local_clients"])

        def send(pane, text):
            rpc("send", pane=pane, text=text, paste=True, enter=True)

        def attach_stream():
            global stream
            stream = Client(fixture, background["pane"], subscribe=False, graphics=False)
            return stream.until(lambda h: h["event_type"] == "pane" and h["meta"]["id"] == stream.pane)

        try:
            start()
            background = create_tab_when_connected(env["GMUX_SOCKET"], name="Background", directory=str(temp))
            foreground = rpc("new", name="Foreground", directory=str(temp))
            with ThreadPoolExecutor(max_workers=24) as requests:
                states = list(requests.map(lambda _: rpc("list"), range(48)))
                assert all(len(state["tabs"]) == 2 for state in states), "Queued GUI requests must all receive replies"
            send(background["pane"], "printf '\\033]777;notify;Build;UNREAD_OSC\\007'")
            wait_for(lambda: tab(background["tab"])["unread"])
            wait_desktop(lambda: alerts)
            alert = alerts.pop()
            assert alert["title"] == "Background — Build" and alert["body"] == "UNREAD_OSC", alert
            assert alert["default-action"] == "app.focus-notification", alert
            target = (rpc("_hello")["daemon"], background["pane"])
            assert alert["default-action-target"] == target, alert
            daemon_pid = rpc("status")["pid"]
            detach()
            assert tab(background["tab"])["unread"]
            start()
            assert rpc("status")["pid"] == daemon_pid
            assert tab(background["tab"])["unread"], "An unread alert must survive window reopening"
            bus.call_sync("dev.gmux.Gmux", "/dev/gmux/Gmux", "org.gtk.Actions", "Activate",
                          GLib.Variant("(sava{sv})", ("focus-notification", [GLib.Variant("(st)", target)], {})),
                          None, Gio.DBusCallFlags.NONE, 3000)
            wait_for(lambda: rpc("_metadata", pane=background["pane"])["meta"]["unread_sequence"] == 0)
            assert not tab(background["tab"])["unread"]
            rpc("focus", pane=foreground["pane"])
            detach()
            assert not tab(background["tab"])["unread"], "The GUI must acknowledge alerts in the daemon"
            start()
            assert not tab(background["tab"])["unread"]
            rpc("notify", pane=foreground["pane"], title="Focused", message="Suppressed")
            rpc("notify", pane=background["pane"], message="DIRECT_ALERT")
            wait_desktop(lambda: alerts)
            assert [(a["title"], a["body"]) for a in alerts] == [("Background", "DIRECT_ALERT")], alerts
            wait_for(lambda: tab(background["tab"])["unread"])
            detach()
            start()
            assert tab(background["tab"])["unread"], "CLI and OSC alerts must share unread state"
            detach()

            queued = background["pane"]
            for index in range(100):
                rpc("notify", pane=queued, title=f"Job {index}", message=f"cli-{index}")
            header = attach_stream()
            assert header["notifications"] == [dict(title=f"Job {i}", body=f"cli-{i}") for i in range(36, 100)], header
            sequence = header["meta"]["unread_sequence"]
            rpc("notify", pane=queued, message="NEWER_ALERT")
            stream.send("mark-read", through=sequence)
            newer = wait_for(lambda: (value := rpc("_metadata", pane=queued)["meta"]["unread_sequence"]) > sequence and value)
            time.sleep(0.1)
            assert rpc("_metadata", pane=queued)["meta"]["unread_sequence"] == newer, "A stale acknowledgement must preserve a new alert"
            stream.send("mark-read", through=newer)
            wait_for(lambda: rpc("_metadata", pane=queued)["meta"]["unread_sequence"] == 0)
            stream.close()
            stream = None
            wait_for(lambda: not rpc("status")["local_clients"])

            previous = newer
            send(queued, "for i in $(seq 0 99); do printf '\\033]777;notify;Build;osc-%s\\007' \"$i\"; done")
            wait_for(lambda: rpc("_metadata", pane=queued)["meta"]["unread_sequence"] >= previous + 100)
            header = attach_stream()
            assert header["notifications"] == [dict(title="Build", body=f"osc-{i}") for i in range(36, 100)], header
            stream.close()
            stream = None
            wait_for(lambda: not rpc("status")["local_clients"])
            start()
            assert tab(background["tab"])["unread"], "Unread state must survive delivery of queued alerts"
            print("PASS: desktop titles, bodies, focus suppression, click routing, "
                  "unread acknowledgements and bounded OSC/CLI replay")
        finally:
            if stream:
                stream.close()
            # Stop the app first, or it could start another daemon.
            stop_process(app)
