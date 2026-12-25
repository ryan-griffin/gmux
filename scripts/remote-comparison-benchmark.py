#!/usr/bin/env python3
"""Compare gmux with OpenSSH over identical emulated links.

Each profile runs in private user and network namespaces: a client and a server
joined by a veth pair with netem delay, bandwidth, and queue limits. No system
sshd, network setting, or user configuration is read or changed.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time

SERVER = "10.77.0.2"
# One-way delay, rate, and per-direction queue in packets.
PROFILES = {
    "lan": ("0.25ms", "1gbit", 1000),
    "wan": ("20ms", "20mbit", 200),
    "slow": ("50ms", "2mbit", 64),
}
# OpenSSH hides keystroke timing by default, which delays echoes and adds traffic.
# The other two variants disable that protection to give its best latency.
SYSTEMS = {
    "ssh": [],
    "ssh-fast": ["-o", "ObscureKeystrokeTiming=no"],
    "ssh-fast-C": ["-o", "ObscureKeystrokeTiming=no", "-C"],
    "gmux": [],
}


def fixtures(path):
    """Write deterministic workloads, plus a shell with a fixed prompt."""
    (path / "flood.sh").write_text(
        "exec yes 'warning: unused variable `value` in crates/client/src/remote.rs:1042:17'\n")
    log = "".join(
        f"\x1b[1;32m   Compiling\x1b[0m crate-{i % 97} v0.{i % 13}.{i * 7919 % 101} "
        f"(/srv/build/{i * 104729 % 1000003:06x}) in {i * 31 % 977}ms\n" for i in range(12000))
    (path / "bulk.log").write_text(log)
    (path / "bulk.sh").write_text(f"cat {path}/bulk.log; printf DONE; sleep .5; echo\n")
    frames = path / "frames"
    frames.mkdir()
    for frame in range(60):
        rows = ["\x1b[H"]
        for row in range(39):
            values = [(frame * 37 + row * 7919 + col * 104729) % 10000 for col in range(6)]
            busy = (frame + row) % 7 == 0
            rows.append(f"\x1b[{row + 1}H\x1b[{'7' if busy else '0'};3{row % 7 + 1}m{4000 + row:6d} root "
                        + " ".join(f"{value / 100:6.2f}" for value in values)
                        + f" \x1b[0m/usr/lib/service-{row} --worker\x1b[K")
        (frames / f"{frame:02}").write_text("".join(rows))
    (path / "tui.py").write_text(
        "import os,sys,time\nstart=time.monotonic()\n"
        "for i in range(60):\n"
        f" os.write(1,open(f'{frames}/{{i:02}}','rb').read())\n"
        " time.sleep(max(0,start+(i+1)/30-time.monotonic()))\n"
        "os.write(1,b'\\x1b[40H\\x1b[KDONE');time.sleep(.5);print()\n")
    (path / "tui.sh").write_text(f"exec {sys.executable} {path}/tui.py\n")
    shell = path / "shell"
    shell.write_text("#!/bin/sh\nstty cols 120 rows 40 2>/dev/null\nexport PS1='READY$ ' ENV=\nexec sh -i\n")
    shell.chmod(0o755)
    for key in ("host", "user"):
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path / key], check=True)
    (path / "group").write_text("".join(
        line for line in Path("/etc/group").read_text().splitlines(True) if not line.startswith("tty:")))


def run(*command):
    subprocess.run(command, check=True)


def as_user(uid, gid):
    return ["unshare", f"--map-user={uid}", f"--map-group={gid}"]


def rpc(path, method, **params):
    from test_support import rpc as call
    return call(path, method, client=False, **params)


def session(args):
    """Create one link and drive one system over it."""
    path, profile = Path(args.fixtures), PROFILES[args.session]
    delay, rate, queue = profile
    # The tty group is unmapped here. Hide its name so sshd keeps the user's group.
    run("mount", "--bind", path / "group", "/etc/group")
    holder = subprocess.Popen(["unshare", "-n", "sleep", "infinity"])
    server_net = ["nsenter", "-n", "-t", str(holder.pid)]
    try:
        own = os.readlink("/proc/self/ns/net")
        while os.readlink(f"/proc/{holder.pid}/ns/net") == own:
            time.sleep(.01)
        run("ip", "link", "add", "client0", "mtu", "1500", "type", "veth", "peer", "name", "server0",
            "netns", str(holder.pid))
        for prefix, link, address in (([], "client0", "10.77.0.1"), (server_net, "server0", SERVER)):
            run(*prefix, "ip", "addr", "add", f"{address}/24", "dev", link)
            # Avoid 64 KiB segments, which a real link would never carry.
            run(*prefix, "ip", "link", "set", link, "gso_max_segs", "1")
            run(*prefix, "ip", "link", "set", link, "up")
            run(*prefix, "ip", "link", "set", "lo", "up")
            run(*prefix, "tc", "qdisc", "add", "dev", link, "root", "netem",
                "delay", delay, "rate", rate, "limit", str(queue))
        user = as_user(args.uid, args.gid)
        print(json.dumps(drive(args, path, args.systems[0], server_net + user, user)))
    finally:
        holder.kill()
        holder.wait()


def drive(args, path, system, server, user):
    with tempfile.TemporaryDirectory(prefix="gmux-compare-") as directory:
        directory = Path(directory)
        env = dict(os.environ, HOME=str(directory), XDG_CONFIG_HOME=str(directory / "config"),
                   XDG_RUNTIME_DIR=str(directory), XDG_STATE_HOME=str(directory / "state"),
                   XDG_CACHE_HOME=str(directory / "cache"), XDG_DATA_HOME=str(directory / "data"),
                   GMUX_SOCKET=str(directory / "gmux.sock"), SHELL=str(path / "shell"), TERM="xterm-256color")
        for name in ("GMUX_PANE", "GMUX_TAB", "SSH_AUTH_SOCK"):
            env.pop(name, None)
        if system == "gmux":
            command = [args.binary, "serve"]
        else:
            command = [shutil.which("sshd"), "-D", "-e", "-f", "/dev/null", "-p", "2222", "-h", path / "host",
                       "-o", "UsePAM=no", "-o", "StrictModes=no", "-o", "PidFile=none",
                       "-o", f"AuthorizedKeysFile={path}/user.pub"]
        log = (directory / "server.log").open("w+")
        process = subprocess.Popen([*server, *command], env=env, stdout=log, stderr=log)
        try:
            if system == "gmux":
                deadline = time.monotonic() + 10
                while not (directory / "gmux.sock").exists():
                    assert time.monotonic() < deadline and process.poll() is None, "Daemon did not start"
                    time.sleep(.02)
                rpc(env["GMUX_SOCKET"], "remote-access-set", remote_access=dict(
                    enabled=True, listen_address=f"{SERVER}:7331", authentication=dict(mode="none")))
                created = rpc(env["GMUX_SOCKET"], "new")
                time.sleep(.5)
                target = ["gmux", f"{SERVER}:7331", created["daemon"], str(created["pane"])]
            else:
                time.sleep(.5)
                target = ["ssh", "ssh", "-F", "/dev/null", "-tt", "-p", "2222", "-i", str(path / "user"),
                          "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=no",
                          "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR",
                          *SYSTEMS[system], SERVER, str(path / "shell")]
            client = subprocess.run([*user, args.client, str(process.pid), "client0", path, str(args.samples),
                                     *target], env=env, capture_output=True, text=True, timeout=120)
            if client.returncode:
                log.seek(0)
                raise SystemExit(f"{system}: {client.stderr}\n{log.read()[-2000:]}")
            return json.loads(client.stdout)
        finally:
            process.terminate()
            process.wait(timeout=15)
            log.close()


def report(results):
    rows = [
        ("Connect to prompt, ms", lambda r: r["setup"]["wall_ms"]),
        ("Echo p50, ms", lambda r: r["echo"]["latency_ms"]["p50"]),
        ("Echo p95, ms", lambda r: r["echo"]["latency_ms"]["p95"]),
        ("Down per key, B", lambda r: r["echo"]["received_bytes"] / r["echo"]["samples"]),
        ("Up per key, B", lambda r: r["echo"]["sent_bytes"] / r["echo"]["samples"]),
        ("Interrupt flood, ms", lambda r: r["flood"]["interrupt_ms"]),
        ("Flood down, KiB", lambda r: r["flood"]["received_bytes"] / 1024),
        ("Flood server CPU, ms", lambda r: r["flood"]["server_cpu_ms"]),
        ("Flood client CPU, ms", lambda r: r["flood"]["client_cpu_ms"]),
        ("Bulk log, ms", lambda r: r["bulk"]["wall_ms"]),
        ("Bulk server CPU, ms", lambda r: r["bulk"]["server_cpu_ms"]),
        ("Bulk client CPU, ms", lambda r: r["bulk"]["client_cpu_ms"]),
        ("Bulk down, KiB", lambda r: r["bulk"]["received_bytes"] / 1024),
        ("TUI, ms", lambda r: r["tui"]["wall_ms"]),
        ("TUI down, KiB", lambda r: r["tui"]["received_bytes"] / 1024),
        ("TUI server CPU, ms", lambda r: r["tui"]["server_cpu_ms"]),
        ("TUI client CPU, ms", lambda r: r["tui"]["client_cpu_ms"]),
        ("Server private, KiB", lambda r: r["server_private_kib"]),
        ("Client private, KiB", lambda r: r["client_private_kib"]),
    ]
    for profile, systems in results.items():
        print(f"\n{profile:22}" + "".join(f"{name:>16}" for name in systems))
        for label, value in rows:
            cells = []
            for result in systems.values():
                try:
                    cells.append(f"{value(result):16.1f}")
                except (KeyError, TypeError):
                    cells.append(f"{'stalled':>16}")
            print(f"{label:22}" + "".join(cells))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, required=True, help="Release gmux executable")
    parser.add_argument("--client", type=Path, required=True, help="Release remote-benchmark example")
    parser.add_argument("--profiles", nargs="+", choices=PROFILES, default=list(PROFILES))
    parser.add_argument("--systems", nargs="+", choices=SYSTEMS, default=list(SYSTEMS))
    parser.add_argument("--samples", type=int, default=25)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--session", help=argparse.SUPPRESS)
    parser.add_argument("--fixtures", help=argparse.SUPPRESS)
    parser.add_argument("--uid", type=int, help=argparse.SUPPRESS)
    parser.add_argument("--gid", type=int, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.session:
        session(args)
        sys.exit()
    # Some distributions keep sshd, ip, and tc outside a user's PATH.
    os.environ["PATH"] += ":/usr/local/sbin:/usr/sbin:/sbin"
    missing = [name for name in ("sshd", "ssh", "ip", "tc") if shutil.which(name) is None]
    if missing:
        parser.error("Missing commands: " + ", ".join(missing))
    args.binary, args.client = args.binary.resolve(), args.client.resolve()
    with tempfile.TemporaryDirectory(prefix="gmux-compare-") as directory:
        fixtures(Path(directory))
        # Every measurement has its own link, server, and client, so they run together.
        workers = {(profile, system): subprocess.Popen(
            ["unshare", "-rnm", sys.executable, __file__, "--binary", args.binary, "--client", args.client,
             "--samples", str(args.samples), "--systems", system, "--session", profile,
             "--fixtures", directory, "--uid", str(os.getuid()), "--gid", str(os.getgid())],
            stdout=subprocess.PIPE, text=True) for profile in args.profiles for system in args.systems}
        results = {profile: {} for profile in args.profiles}
        for (profile, system), worker in workers.items():
            output = worker.communicate()[0]
            if worker.returncode:
                raise SystemExit(f"Failed: {profile} {system}")
            results[profile][system] = json.loads(output)
    report(results)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(dict(
            platform=platform.platform(), profiles={name: PROFILES[name] for name in args.profiles},
            ssh=subprocess.run(["ssh", "-V"], capture_output=True, text=True).stderr.strip(),
            sha256=hashlib.sha256(args.binary.read_bytes()).hexdigest(), results=results), indent=2) + "\n")
