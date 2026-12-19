#!/usr/bin/env python3
"""Check execution ownership, client isolation, daemon identities, and durable IDs."""
import fcntl
import json
import os
from pathlib import Path
import socket
import subprocess

from cargo_test_support import cargo_binary
from stream_test_support import Client, PROTOCOL_VERSION
from test_support import AppFixture, scenario, wait_for

binary = cargo_binary("gmux")
artifacts = Path(__file__).resolve().parent.parent / "artifacts"
artifacts.mkdir(exist_ok=True)


def start(fixture, log):
    process = fixture.start(binary, "serve", stdout=log, stderr=log)
    wait_for(lambda: fixture.rpc("_hello"))
    return process


with (artifacts / "ownership-smoke.log").open("w") as log, \
        AppFixture(prefix="gmux-owner-a-") as a, AppFixture(prefix="gmux-owner-b-") as b:
    invalid_client = a.config / "clients/gtk/state.json"
    invalid_client.write_text("{invalid client state")
    a.settings_path.write_text("invalid preferences")
    first, second = start(a, log), start(b, log)
    with scenario("distinct daemons qualify equal numeric tab and pane IDs"):
        x, y = a.rpc("new"), b.rpc("new")
        assert (x["tab"], x["pane"]) == (y["tab"], y["pane"])
        identity, other = (f.rpc("_hello")["daemon"] for f in (a,b))
        assert identity != other
        listed = a.rpc("list")
        assert listed["tabs"][0]["reference"] == dict(daemon=identity, id=x["tab"])
        assert listed["tabs"][0]["panes"][0]["reference"] == dict(daemon=identity, id=x["pane"])
        with socket.socket(socket.AF_UNIX) as wrong:
            wrong.settimeout(3)
            wrong.connect(a.env["GMUX_SOCKET"] + ".stream")
            wrong.sendall((json.dumps(dict(method="attach", version=PROTOCOL_VERSION, daemon=other)) + "\n").encode())
            assert wrong.recv(4) == b"", "An attach for another daemon must disconnect"

    with scenario("daemon rejects organization and presentation without touching execution"):
        path = a.config / "execution.json"
        before = path.read_bytes()
        for method, params in [("workspace-add",dict(name="Project")),("move",dict(tab=x["tab"],workspace=1)),
                               ("_desktop-save",dict(desktop={},revision=0)),("_presentation",dict(session={})),
                               ("focus",dict(pane=x["pane"])),("new",dict(workspace=1))]:
            assert "error" in a.rpc(method, check=False, **params), method
        assert path.read_bytes() == before
        state = a.rpc("_state")
        assert "desktop" not in state and "catalog" not in state
        assert set(state["execution"]) == {"tabs"}, state
        assert all("workspace" not in tab and "active" not in tab for tab in state["execution"]["tabs"])
        assert invalid_client.read_text() == "{invalid client state"
        assert a.settings_path.read_text() == "invalid preferences"
        assert not (a.config / "desktop.json").exists() and not (a.config / "workspaces.json").exists()

    with scenario("persistence failures remain warnings on successful command outcomes and snapshots"):
        path = a.config / "execution.json"
        saved = path.read_bytes()
        before = a.rpc("_state")["revision"]
        path.unlink()
        path.mkdir()  # Atomic replacement cannot overwrite a directory.
        try:
            outcome = a.rpc("rename", tab=x["tab"], name="Unsaved outcome")
            assert outcome["ok"] and outcome["daemon"] == identity, outcome
            assert "Could not save execution" in outcome["warning"] and "error" not in outcome, outcome
            reply = a.rpc("_execution", request=dict(method="rename", tab=x["tab"], name="Unsaved snapshot"))
            assert reply["result"]["ok"] and reply["revision"] > before, reply
            assert "Could not save execution" in reply["result"]["warning"], reply
            assert reply["execution"]["tabs"][0]["name"] == "Unsaved snapshot", reply
        finally:
            path.rmdir()
            path.write_bytes(saved)

    with scenario("deleted IDs remain reserved and client files are ignored on restart"):
        transient = a.rpc("new")
        greatest = a.rpc("split",pane=transient["pane"])["pane"]
        a.rpc("close-tab",tab=transient["tab"])
        a.rpc("stop")
        assert first.wait(timeout=8) == 0
        saved = json.loads((a.config / "execution.json").read_text())
        ids = json.loads((a.config / "daemon-id.json").read_text())
        assert "last_id" not in saved
        assert ids["daemon"] == identity
        assert ids["reserved_through"] >= greatest
        assert saved["scrollback"], "Stop must publish checkpoint references on disk"
        first = start(a,log)
        state = a.rpc("_state")
        assert set(state["execution"]) == {"tabs"}, state
        assert state["daemon"] == identity
        with scenario("control replies and reconnect streams contain only client execution fields"):
            client = Client(a, x["pane"])
            try:
                attached = client.state(state["revision"])
                assert set(attached["execution"]) == {"tabs"}, attached
                assert attached["daemon"] == identity
                reply = a.rpc("_execution", request=dict(method="rename", tab=x["tab"], name="Restored"))
                assert set(reply["execution"]) == {"tabs"}, reply
                assert reply["revision"] > state["revision"]
                updated = client.state(reply["revision"])
                assert updated["revision"] >= reply["revision"]
                assert updated["execution"] == reply["execution"]
                assert updated["daemon"] == identity
            finally:
                client.close()
        assert a.rpc("_hello")["daemon"] == identity
        assert a.rpc("status")["panes"] == 1
        replacement = a.rpc("new")
        assert replacement["tab"] > greatest and replacement["pane"] > greatest
        # Also exercise an empty topology, where no live ID can rebuild the allocator.
        a.rpc("close-tab", tab=x["tab"])
        a.rpc("close-tab", tab=replacement["tab"])
        a.rpc("stop")
        assert first.wait(timeout=8) == 0
        saved = json.loads((a.config / "execution.json").read_text())
        ids = json.loads((a.config / "daemon-id.json").read_text())
        assert not saved["tabs"] and "last_id" not in saved
        assert ids["daemon"] == identity
        assert ids["reserved_through"] >= replacement["pane"]
        first = start(a, log)
        assert a.rpc("_hello")["daemon"] == identity
        fresh = a.rpc("new")
        assert fresh["tab"] > replacement["pane"] and fresh["pane"] > fresh["tab"]
        a.rpc("stop")
        assert first.wait(timeout=8) == 0
        assert second.poll() is None and b.rpc("status")["panes"] == 1
        assert invalid_client.read_text() == "{invalid client state"

    with scenario("removing the identity record gives restored tabs a new daemon identity"):
        (a.config / "daemon-id.json").unlink()
        first = start(a, log)
        assert a.rpc("_hello")["daemon"] != identity
        assert a.rpc("list")["tabs"][0]["id"] == fresh["tab"]
        a.rpc("stop")
        assert first.wait(timeout=8) == 0

    with AppFixture(prefix="gmux-crash-ids-") as crash:
        ids_path = crash.config / "daemon-id.json"
        exec_lock = crash.config / ".execution.json.lock"
        with scenario("IDs published during a pending layout save survive a crash"):
            process = start(crash, log)
            identity = crash.rpc("_hello")["daemon"]
            durable = crash.rpc("new", name="Durable")
            with exec_lock.open("a") as lock, socket.socket(socket.AF_UNIX) as peer:
                fcntl.flock(lock, fcntl.LOCK_EX)
                peer.settimeout(10)
                peer.connect(crash.env["GMUX_SOCKET"])
                peer.sendall(b'{"method":"new","name":"Pending"}\n')
                pending = wait_for(lambda: next(
                    (t for t in crash.rpc("_state")["execution"]["tabs"] if t["name"] == "Pending"), None
                ))
                process.kill()
                process.wait(timeout=5)
            process = start(crash, log)
            assert crash.rpc("_hello")["daemon"] == identity
            assert [t["id"] for t in crash.rpc("list")["tabs"]] == [durable["tab"]]
            after_pending = crash.rpc("new")
            assert after_pending["tab"] > max(pending["id"], pending["layout"]["Pane"])

        with scenario("failed layout saves across a reservation boundary never recycle IDs"):
            boundary = json.loads(ids_path.read_text())["reserved_through"]
            exec_lock.unlink()
            exec_lock.mkdir()
            exposed = after_pending["pane"]
            while exposed <= boundary:
                created = crash.rpc("new")
                assert created.get("warning"), created
                assert exposed < created["tab"] < created["pane"]
                exposed = created["pane"]
                crash.rpc("close-tab", tab=created["tab"])
            process.kill()
            process.wait(timeout=5)
            exec_lock.rmdir()
            process = start(crash, log)
            assert crash.rpc("_hello")["daemon"] == identity
            after_failed = crash.rpc("new")
            assert exposed < after_failed["tab"] < after_failed["pane"]
            crash.rpc("stop")
            assert process.wait(timeout=8) == 0

        with scenario("an invalid identity stops startup without overwriting saved state"):
            exec_path = crash.config / "execution.json"
            exec_bytes = exec_path.read_bytes()
            ids_path.write_text("{corrupt")
            failed = subprocess.run([binary, "serve"], env=crash.env, capture_output=True, text=True, timeout=8)
            assert failed.returncode > 0 and "daemon-id.json" in failed.stderr, failed
            assert ids_path.read_text() == "{corrupt"
            assert exec_path.read_bytes() == exec_bytes

    with AppFixture(prefix="gmux-runtime-ids-") as runtime:
        process = start(runtime, log)
        ids_path = runtime.config / "daemon-id.json"
        original = ids_path.read_bytes()
        boundary = json.loads(original)["reserved_through"]
        base = runtime.rpc("new", name="Base")
        with scenario("a corrupt reservation prevents new allocations without changing live tabs"):
            ids_path.write_text("{corrupt")
            for _ in range((boundary - base["pane"]) // 2):
                tab = runtime.rpc("new")
                runtime.rpc("close-tab", tab=tab["tab"])
            before = runtime.rpc("_state")
            failed = runtime.rpc("new", check=False)
            assert "Could not durably reserve IDs" in failed["error"], failed
            assert ids_path.read_text() == "{corrupt"
            ids_path.write_bytes(original)

        # Search and write permissions allow rename, but opening the directory for sync needs read access.
        mode = runtime.config.stat().st_mode
        try:
            runtime.config.chmod(0o300)
            if not os.access(runtime.config, os.R_OK):
                with scenario("retrying a renamed reservation still requires a successful directory sync"):
                    for _ in range(2):
                        failed = runtime.rpc("new", check=False)
                        assert "Could not durably reserve IDs" in failed["error"], failed
                        assert json.loads(ids_path.read_text())["reserved_through"] > boundary
        finally:
            runtime.config.chmod(mode)
        after = runtime.rpc("_state")
        assert after["revision"] == before["revision"] and after["execution"] == before["execution"]
        assert runtime.rpc("new")["tab"] == boundary + 1
        runtime.rpc("stop")
        assert process.wait(timeout=8) == 0

    with scenario("a busy reservation lock cannot block signal shutdown"), AppFixture(prefix="gmux-lock-ids-") as locked:
        process = start(locked, log)
        boundary = json.loads((locked.config / "daemon-id.json").read_text())["reserved_through"]
        with (locked.config / ".daemon-id.json.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for _ in range(boundary // 4 + 1):
                tab = locked.rpc("new")
                locked.rpc("close-tab", tab=tab["tab"])
            process.terminate()
            assert process.wait(timeout=3) == 0

print("PASS: daemon execution ownership, client file isolation, identities, stale attach rejection, and durable IDs")
