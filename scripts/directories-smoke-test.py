#!/usr/bin/env python3
"""Check Unix working directories through shell changes, clients, saves and restart."""
from contextlib import closing
import json
import os
from pathlib import Path
import socket
import subprocess

from cargo_test_support import cargo_binary
from stream_test_support import Client
from test_support import AppFixture, directory_value, in_deleted_directory, scenario, wait_for

gmux = cargo_binary("gmux")
artifacts = Path(__file__).resolve().parent.parent / "artifacts"
artifacts.mkdir(exist_ok=True)


def directories(execution):
    return {int(pane): path for tab in execution["tabs"] for pane, path in tab["directories"].items()}


with (artifacts / "directories-smoke.log").open("w") as log, AppFixture() as server, AppFixture() as remote:
    # The encoded home directory exceeds 4 KiB in the TCP handshake reply.
    home = server.path.joinpath(*(["h" * 240] * 13), os.fsdecode(b"home-\xfe"))
    raw = server.path / os.fsdecode(b"project-\xff")
    sibling = server.path / "project-\ufffd"
    for path in (home, raw, sibling):
        path.mkdir(parents=True)
    raw_value = directory_value(raw)
    home_value = directory_value(home)
    server.env["HOME"] = str(home)
    subprocess.run(["git", "-C", raw, "init", "-q", "-b", "raw-branch"], check=True)
    address = server.start_server(gmux, stdout=log, stderr=log)
    remote.rpc("connection-add", name="owner", address=address, authentication={"mode": "none"})

    def cli(*args, local=False):
        command = [gmux, "--json"] if local else [gmux, "--json", "--connection", "owner"]
        env = server.env if local else remote.env
        return json.loads(subprocess.check_output([*command, *args], env=env, timeout=10))

    with scenario("ambiguous directory fields cannot open a pane through RPC or the Unix socket"):
        request = ('{"method":"new","directory":{"unix_base64":"L/8=","unix_base64":"%s"}}'
                   % raw_value["unix_base64"])
        result = subprocess.run([gmux, "rpc", request], env=server.env, capture_output=True, timeout=10)
        assert result.returncode and b"Duplicate" in result.stderr, result
        with socket.socket(socket.AF_UNIX) as stream:
            stream.settimeout(5)
            stream.connect(server.env["GMUX_SOCKET"])
            stream.sendall(request.encode() + b"\n")
            assert "error" in json.loads(stream.makefile("rb").readline())
        assert not cli("list", local=True)["tabs"]

    with scenario("local and TCP clients preserve the daemon home and explicit starting directories"):
        for local in (True, False):
            assert cli("status", local=local)["home_directory"] == home_value
            assert cli("rpc", '{"method":"_hello"}', local=local)["home_directory"] == home_value
        pane = cli("new", "--directory", server.path, local=True)["pane"]
        other = cli("new", "--directory", sibling)["pane"]

    with scenario("local CLI and RPC directories resolve from the caller, which needs its own only for relative paths"):
        def new(directory):
            yield [gmux, "--json", "new", "--directory", directory]
            yield [gmux, "rpc", json.dumps(dict(method="new", directory=directory_value(directory)))]

        def opened(command, **options):
            created = json.loads(subprocess.check_output(command, env=server.env, timeout=10, **options))
            meta = cli("metadata", "--pane", str(created["pane"]), local=True)["meta"]
            cli("close-tab", "--tab", str(created["tab"]), local=True)
            return meta["directory"]

        for command in new(Path(raw.name)):
            assert opened(command, cwd=server.path) == raw_value
        deleted = server.path / "deleted"
        for path, expected in ((raw, raw_value), (Path("~"), home_value)):
            for command in new(path):
                assert opened(in_deleted_directory(deleted, *command)) == expected
        for command in new(Path(raw.name)):
            result = subprocess.run(in_deleted_directory(deleted, *command), env=server.env, capture_output=True, timeout=10)
            assert result.returncode and b"working directory" in result.stderr, result
        # A remote destination never uses the caller's directory.
        request = json.dumps(dict(method="new", directory=sibling.name))
        result = subprocess.run([gmux, "--connection", "owner", "rpc", request], env=remote.env, cwd=server.path,
                                capture_output=True, timeout=10)
        assert result.returncode and b"absolute" in result.stderr, result

    with scenario("a shell changes directory while unrelated panes and Git stay live"), \
            closing(Client(server, pane)) as stream, closing(Client(remote, other, connection="owner")) as peer:
        stream.send("paste", text=r"cd $'project-\xff' && printf 'CHANGED\n'", enter=True)
        stream.until(lambda event: event.get("meta", {}).get("directory") == raw_value)
        stream.send("git-subscribe", panes=[pane])
        branch = stream.until(lambda event: event.get("branch") == "raw-branch")
        assert branch["directory"] == raw_value
        peer.send("paste", text=r"printf 'STILL_HERE\n'", enter=True)
        assert peer.output("STILL_HERE")["meta"]["directory"] == str(sibling)
        expected = {pane: raw_value, other: str(sibling)}
        for local in (True, False):
            meta = cli("metadata", "--pane", str(pane), local=local)["meta"]
            assert meta["directory"] == raw_value and meta["title"] == sibling.name, meta
            panes = [p for tab in cli("list", local=local)["tabs"] for p in tab["panes"]]
            assert {p["id"]: p["directory"] for p in panes} == expected

        created = cli("new", "--directory", raw)
        assert "warning" not in created, created
        split = cli("split", "--pane", str(pane))
        assert "warning" not in split, split
        expected[created["pane"]] = expected[split["pane"]] = raw_value
        state = server.rpc("state")
        assert state["home_directory"] == home_value
        assert directories(state["execution"]) == expected
        for client in (stream, peer):
            assert directories(client.state(state["revision"])["execution"]) == expected
        saved = server.config / "execution.json"
        assert directories(json.loads(saved.read_text())) == expected

    with scenario("the restarted shells actually run in the saved directories"):
        stopped = cli("stop", local=True)
        assert not stopped.get("warning"), stopped
        assert server.processes[-1].wait(timeout=8) == 0
        assert directories(json.loads(saved.read_text())) == expected
        server.start(gmux, "serve", stdout=log, stderr=log)
        wait_for(lambda: server.rpc("status"))
        assert directories(server.rpc("state")["execution"]) == expected
        for pane_id in expected:
            marker = f"restored-{pane_id}"
            server.rpc("send", pane=pane_id, text=f"printf ok > {marker}", enter=True)
            wait_for(((sibling if pane_id == other else raw) / marker).exists)
