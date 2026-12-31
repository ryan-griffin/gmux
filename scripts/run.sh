#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
gmux_isolated=false
if [[ ${1:-} == --isolated ]]; then
    gmux_isolated=true
    shift
fi
if [[ -z ${GHOSTTY_PREFIX:-} ]]; then
    ./scripts/bootstrap-ghostty.sh
fi
gmux_binaries=$(python3 ./scripts/cargo_build.py gmux-gtk gmux)
mapfile -t gmux_binaries <<< "$gmux_binaries"
if ! "$gmux_isolated"; then
    exec "${gmux_binaries[0]}" "$@"
fi

# Give this checkout its own daemon, saved state, and application, even when the
# calling shell runs inside a pane of the installed app.
unset GMUX_TAB GMUX_PANE GMUX_DAEMON GMUX_RESOURCES_DIR
# Resolve symlinks so every path to this checkout reaches the same instance.
gmux_id=$(pwd -P | sha256sum | cut -c1-12)
# Socket paths have a short length limit, so keep them out of the checkout.
gmux_runtime="${XDG_RUNTIME_DIR:-/tmp}/gmux-dev-$gmux_id"
mkdir -p -m 700 "$gmux_runtime"
if [[ ! -O $gmux_runtime || -L $gmux_runtime ]]; then
    printf 'Not using %s: it belongs to someone else.\n' "$gmux_runtime" >&2
    exit 1
fi
export GMUX_APP_ID="dev.gmux.Gmux.dev$gmux_id"
export GMUX_SOCKET="$gmux_runtime/gmux.sock"
export XDG_CONFIG_HOME="$PWD/artifacts/isolated"
# Help and version output need neither a daemon nor the lock below.
if [[ ${1:-} == help ]]; then exec "${gmux_binaries[0]}" "$@"; fi
for gmux_argument; do
    case $gmux_argument in
        --) break ;;
        -h | --help | -V | --version) exec "${gmux_binaries[0]}" "$@" ;;
    esac
done
gmux_settings="$XDG_CONFIG_HOME/gmux/clients/gtk/settings.json"
if [[ ! -e $gmux_settings ]]; then
    mkdir -p "${gmux_settings%/*}"
    printf '{"local_daemon_enabled": true}\n' > "$gmux_settings"
fi
printf 'Isolated Gmux. To control it from another shell:\n'
printf '  unset GMUX_TAB GMUX_PANE GMUX_DAEMON\n'
printf '  export GMUX_APP_ID=%q GMUX_SOCKET=%q XDG_CONFIG_HOME=%q\n' \
    "$GMUX_APP_ID" "$GMUX_SOCKET" "$XDG_CONFIG_HOME"
printf '  %q --help\n' "${gmux_binaries[@]}"

# Runs of the same build share one instance, and each holds a shared lock. The
# last to exit stops the daemon so the next run never connects to an older build.
exec 9> "$gmux_runtime/run.lock"
gmux_waiting=false
gmux_app=
gmux_stopping=false
try_lock() {
    flock -n "$1" 9 && return
    # Status 1 means another run holds the lock; anything else is an error.
    (( $? == 1 )) || exit 1
    return 1
}
finish() {
    local status=$?
    trap '' INT TERM HUP
    if flock -n -x 9 && [[ -S $GMUX_SOCKET ]]; then
        "${gmux_binaries[1]}" stop --force >/dev/null 9>&- || status=1
    fi
    # Anything the app started may still hold the inherited lock.
    flock -u 9
    exit "$status"
}
trap finish EXIT
trap 'gmux_stopping=true; [[ -z $gmux_app ]] || kill "$gmux_app" 2>/dev/null || true' INT TERM HUP
while ! "$gmux_stopping"; do
    # Another run may rebuild the binaries while this one waits.
    gmux_build=$(stat -Lc '%i %Y %s' "${gmux_binaries[@]}")
    if try_lock -x; then
        # Clear out a daemon left by a killed run, then start this build's own.
        # Starting it here, in its own session, means an interrupted launch
        # cannot leave one behind that is still starting up.
        "${gmux_binaries[1]}" stop --force >/dev/null 2>&1 9>&- || true
        if python3 -c 'import json, sys; sys.exit(not json.load(open(sys.argv[1])).get("local_daemon_enabled"))' "$gmux_settings"; then
            setsid --wait "${gmux_binaries[1]}" serve --background 9>&-
        fi
        printf '%s\n' "$gmux_build" > "$gmux_runtime/build"
        flock -s 9
        break
    fi
    if try_lock -s; then
        if [[ $(cat "$gmux_runtime/build" 2>/dev/null) == "$gmux_build" ]]; then break; fi
        flock -u 9
        if ! "$gmux_waiting"; then
            printf 'Waiting for an older build of this checkout to exit...\n'
            gmux_waiting=true
        fi
    fi
    sleep 0.1
done
if "$gmux_stopping"; then exit 130; fi
# The app keeps the lock, so it still counts as running if this script is killed.
"${gmux_binaries[0]}" "$@" &
gmux_app=$!
# The signal may have arrived before the app's ID was known.
if "$gmux_stopping"; then kill "$gmux_app" 2>/dev/null || true; fi
gmux_status=0
wait "$gmux_app" || gmux_status=$?
# A trapped signal interrupts wait before the app has exited.
while kill -0 "$gmux_app" 2>/dev/null; do
    gmux_status=0
    wait "$gmux_app" || gmux_status=$?
done
exit "$gmux_status"
