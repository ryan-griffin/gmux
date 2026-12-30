#!/usr/bin/env python3
"""Install the pinned libghostty-vt in .deps/, reusing this user's cached builds.

Never changes system packages."""
import argparse
from contextlib import contextmanager, nullcontext
import fcntl
import hashlib
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile

# Read at once so an edit during the build cannot end up under this ID.
SCRIPT = Path(__file__).read_bytes()
ROOT = Path(__file__).resolve().parent.parent
DEPS = ROOT / ".deps"
PREFIX = DEPS / "ghostty"
CACHE = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "gmux/libghostty"
VERSION = "1.1.0"
# Peeled vt-1.1.0 tag. Checkpoints require this exact source revision.
REVISION = "58deb5fb92503433c9da25047f9e7932b0ef1a2c"
SOURCE_SHA256 = "e6bc7f1299b57c74c61fbf8d8a05cc102974d0a848731dae568bb7a362eee570"
DEPS_SHA256 = "a4165a3ad16193a0740eb77d1b1379d43cfd90f42d42a89bf74ce21794eb5ac8"
# Wuffs package in the release dependency archive.
WUFFS_PACKAGE = "N-V-__8AAP5JWgCGP_AD0teWpa4krRvE9VPZzvviGdbmN4jI"
# Must match the source's build.zig.zon and src/build/zig.zig requirement.
ZIG_VERSION = "0.17.0"
ZIG_SHA256 = {
    "x86_64": "1cbe9df9f27e6b78d14ccbca43b6703a404ef79ef1c463de901d7f088d4e2026",
    "aarch64": "9e8d11661d4ae3bd57702a3832781e23ad151dde5798e16a5ccd503f65234ff8",
}
PATCHES = [ROOT / "scripts/patches/ghostty-media-keys.patch",
           ROOT / "scripts/patches/ghostty-clipboard-reads.patch",
           ROOT / "scripts/patches/ghostty-snapshot-state.patch",
           ROOT / "scripts/patches/ghostty-glyphs.patch",
           ROOT / "scripts/patches/ghostty-kitty-limits.patch",
           ROOT / "scripts/patches/ghostty-kitty-animation.patch",
           ROOT / "scripts/patches/ghostty-kitty-geometry.patch",
           ROOT / "scripts/patches/ghostty-kitty-budget.patch",
           ROOT / "scripts/patches/ghostty-kitty-media.patch",
           ROOT / "scripts/patches/ghostty-visibility.patch",
           ROOT / "scripts/patches/ghostty-zero-width-dirty.patch",
           ROOT / "scripts/patches/ghostty-default-colors-dirty.patch",
           ROOT / "scripts/patches/ghostty-column-mode.patch",
           ROOT / "scripts/patches/ghostty-erase-above.patch",
           ROOT / "scripts/patches/ghostty-command-clear.patch"]


def download(url, destination, checksum):
    def valid(path):
        with path.open("rb") as archive:
            return hashlib.file_digest(archive, "sha256").hexdigest() == checksum

    mismatch = f"Checksum mismatch for {url}; run bootstrap again to download a fresh copy."
    if destination.exists():
        if not valid(destination):
            destination.unlink()
            raise SystemExit(mismatch)
        return
    with tempfile.NamedTemporaryFile(dir=destination.parent, prefix=f".{destination.name}.",
                                     suffix=".tmp", delete=False) as file:
        temporary = Path(file.name)
    try:
        subprocess.run(["curl", "--fail", "--location", "--silent", "--show-error", "--retry", "3", url, "-o", str(temporary)], check=True)
        if not valid(temporary):
            raise SystemExit(mismatch)
        temporary.replace(destination)
    finally:
        temporary.unlink(missing_ok=True)


def extract(archive_path, destination, *, tree_name=None, patches=()):
    # Publish only a complete tree so a failed extraction is retried next time.
    with tempfile.TemporaryDirectory(dir=destination.parent, prefix=f".{destination.name}.") as directory:
        with tarfile.open(archive_path) as archive:
            archive.extractall(directory, filter="data")
        tree = Path(directory, tree_name or destination.name)
        if not tree.is_dir():
            raise SystemExit(f"{archive_path} does not contain {tree.name}")
        for patch in patches:
            subprocess.run(["patch", "--batch", "--forward", "--fuzz=0", "-p1"],
                           cwd=tree, input=patch, check=True)
        tree.replace(destination)


def lock(path):
    """Return a file that holds an exclusive lock until it is closed."""
    path.parent.mkdir(parents=True, exist_ok=True)
    file = path.open("a")
    try:
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("Waiting for another libghostty-vt bootstrap...", flush=True)
        fcntl.flock(file, fcntl.LOCK_EX)
    return file


@contextmanager
def cache_entry(build_id):
    """Lock and yield this build's cache path, or yield None if the cache is unusable."""
    try:
        file = lock(CACHE / f"{build_id}.lock")
    except OSError as error:
        print(f"Building without the shared cache: {error}", flush=True)
        yield None
        return
    # Checkouts that need the same build wait here for the first one.
    with file:
        yield CACHE / build_id


def tree_digest(tree, build_id):
    digest = hashlib.sha256(build_id.encode())
    for path in sorted(tree.rglob("*")):
        # Record links themselves: one retargeted into the cache would let a
        # checkout write there while its content still matched.
        if path.is_symlink():
            content = b"link " + os.fsencode(path.readlink())
        elif path.is_file():
            with path.open("rb") as file:
                content = hashlib.file_digest(file, "sha256").digest()
        else:
            continue
        # Length prefixes keep names and contents from running together.
        for field in (os.fsencode(path.relative_to(tree)), content):
            digest.update(len(field).to_bytes(8) + field)
    return digest.hexdigest()


def copy_tree(source, destination):
    # Skip copy2: Cargo needs fresh timestamps to notice a different library.
    shutil.copytree(source, destination, symlinks=True, copy_function=shutil.copy)


def replace_tree(source, destination):
    # Renaming keeps libraries mapped by running daemons intact.
    with tempfile.TemporaryDirectory(dir=destination.parent, prefix=f".{destination.name}.") as directory:
        if destination.exists() or destination.is_symlink():
            destination.rename(Path(directory, "old"))
        source.rename(destination)


def complete(tree):
    return all((tree / file).is_file() and (tree / file).stat().st_size for file in (
        "include/gmux/wuffs-v0.4.c", "include/gmux/wuffs-LICENSE-MIT",
        "include/ghostty/vt.h", "include/ghostty/vt/terminal.h", "lib/libghostty-vt.so", "lib/libghostty-vt.so.1"))


def installed(build_id):
    stamp = PREFIX / ".bootstrap-id"
    return stamp.is_file() and stamp.read_bytes() == build_id.encode() and complete(PREFIX)


def install(tree, build_id):
    # Copy so writes to this checkout's prefix cannot reach the shared cache.
    with tempfile.TemporaryDirectory(dir=DEPS, prefix=".install.") as directory:
        staged = Path(directory, "ghostty")
        copy_tree(tree, staged)
        for file in (staged / "lib/pkgconfig").glob("*.pc"):
            lines = file.read_text().splitlines(keepends=True)
            file.write_text("".join(f"prefix={PREFIX}\n" if line.startswith("prefix=") else line
                                    for line in lines))
        (staged / ".bootstrap-id").write_text(build_id)
        replace_tree(staged, PREFIX)


def install_cached(entry, build_id):
    """Install the cached tree if it still matches the digest saved with it."""
    tree, digest = entry / "ghostty", entry / "sha256"
    try:
        if complete(tree) and digest.read_bytes() == tree_digest(tree, build_id).encode():
            install(tree, build_id)
            return True
    except OSError as error:
        print(f"Could not use the cached libghostty-vt: {error}", flush=True)
    return False


def publish(tree, entry, build_id):
    with tempfile.TemporaryDirectory(dir=entry.parent, prefix=f".{entry.name}.") as directory:
        staged = Path(directory, "entry")
        staged.mkdir()
        copy_tree(tree, staged / "ghostty")
        (staged / "sha256").write_text(tree_digest(staged / "ghostty", build_id))
        replace_tree(staged, entry)


def fetch(suffix, checksum):
    archive = DEPS / f"libghostty-vt-{VERSION}{suffix}.tar.gz"
    download(f"https://release.files.ghostty.org/libghostty-vt/{VERSION}/{archive.name}", archive, checksum)
    return archive


def extract_source(destination, patches):
    extract(fetch("", SOURCE_SHA256), destination, tree_name=f"libghostty-vt-{VERSION}", patches=patches)


def build(directory, arch, patches):
    """Build in an empty directory and return the installed tree."""
    # Extract every time, including Zig, whose own library is compiled in: edited
    # sources must never be cached under the patches' ID.
    source, dependencies, zig, prefix = (directory / name for name in ("source", "deps", "zig", "ghostty"))
    extract_source(source, patches)
    extract(fetch("-deps", DEPS_SHA256), dependencies, tree_name=f"libghostty-vt-{VERSION}-deps")

    zig_name = f"zig-{arch}-linux-{ZIG_VERSION}"
    zig_archive = DEPS / f"{zig_name}.tar.xz"
    download(f"https://ziglang.org/download/{ZIG_VERSION}/{zig_archive.name}", zig_archive, ZIG_SHA256[arch])
    extract(zig_archive, zig, tree_name=zig_name)

    # --system resolves every package from the release dependency bundle without
    # network access. Keep this compiler cache separate from older Zig fetch caches:
    # Zig 0.17 can fail when its global cache contains package archives.
    env = dict(os.environ, ZIG_GLOBAL_CACHE_DIR=str(DEPS / "zig-build-cache"),
               ZIG_LOCAL_CACHE_DIR=str(directory / "zig-cache"))
    # Cached installations must run on other CPUs of the same architecture.
    command = [str(zig / "zig"), "build", "--system", str(dependencies), "-Dsimd=true",
               "-Doptimize=ReleaseFast", "-Dcpu=baseline", "--prefix", str(prefix), "-j4"]
    print(f"Building libghostty-vt {VERSION}...", flush=True)
    subprocess.run(command, cwd=source, env=env, check=True)
    wuffs = prefix / "include/gmux"
    wuffs.mkdir(parents=True)
    wuffs_package = dependencies / WUFFS_PACKAGE
    shutil.copyfile(wuffs_package / "release/c/wuffs-v0.4.c", wuffs / "wuffs-v0.4.c")
    shutil.copyfile(wuffs_package / "LICENSE-MIT", wuffs / "wuffs-LICENSE-MIT")
    return prefix


def build_and_install(build_id, arch, patches, entry):
    with tempfile.TemporaryDirectory(dir=DEPS, prefix=".build.") as directory:
        tree = build(Path(directory), arch, patches)
        if not complete(tree):
            raise SystemExit("The libghostty-vt build did not produce every required file.")
        install(tree, build_id)
        if entry:
            try:
                publish(tree, entry, build_id)
            except OSError as error:
                print(f"Could not cache libghostty-vt: {error}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--no-cache", action="store_true", help="Neither read nor write the shared build cache")
    parser.add_argument("--rebuild", action="store_true",
                        help="Build again, replacing the installed and cached copies")
    parser.add_argument("--source", action="store_true",
                        help="Extract the patched source in .deps/ for reading or patch work, without building")
    args = parser.parse_args()
    if args.source and (args.no_cache or args.rebuild):
        parser.error("--source does not build, so it cannot be combined with other options.")
    arch = {"x86_64": "x86_64", "aarch64": "aarch64"}.get(platform.machine())
    if not arch or platform.system() != "Linux":
        raise SystemExit("Bootstrap supports x86_64 and aarch64 Linux. Set GHOSTTY_PREFIX for another platform.")

    # Like the script, read patches once, before waiting for any lock.
    patches = [patch.read_bytes() for patch in PATCHES]
    # Hash each one so moving a hunk between patches also changes the ID.
    patch_hash = hashlib.sha256(b"".join(hashlib.sha256(patch).digest() for patch in patches)).hexdigest()
    build_id = hashlib.sha256(SCRIPT + patch_hash.encode() + arch.encode()).hexdigest()
    with lock(DEPS / ".bootstrap.lock"):
        if args.source:
            source = DEPS / f"libghostty-vt-{VERSION}-{patch_hash[:12]}"
            if not source.is_dir():
                extract_source(source, patches)
            print(f"Patched libghostty-vt source is in {source}")
            return
        if args.rebuild or not installed(build_id):
            with nullcontext() if args.no_cache else cache_entry(build_id) as entry:
                if args.rebuild or not entry or not install_cached(entry, build_id):
                    build_and_install(build_id, arch, patches, entry)
    print(f"libghostty-vt is ready in {PREFIX}")


if __name__ == "__main__":
    main()
