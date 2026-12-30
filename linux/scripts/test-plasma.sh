#!/usr/bin/env bash
# Run after cargo build --locked -p frame-tools. No Plasma session or plugin install needed.
# Pass --manager after also building frame-ui to check late plugin startup and recovery.
# Pass --mirror to test one video decoder across two outputs (requires ffmpeg and libmpv).
# QML6, FRAME_TOOLS_BIN and FRAME_UI_BIN may point to other builds.
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
cd "$(dirname "$script")/../.."
tools=${FRAME_TOOLS_BIN:-${CARGO_TARGET_DIR:-target}/debug/frame-tools}
qml=${QML6:-qml6}
[[ -x "$tools" ]] || { echo "Build frame-tools first: $tools is missing" >&2; exit 2; }
command -v "$qml" >/dev/null || { echo 'Set QML6 to the Qt 6 qml executable.' >&2; exit 2; }

scratch=$(mktemp -d /tmp/frame-plasma.XXXXXXXX)
server=
session=
worker=
cleanup() {
    local status=$? pid
    for pid in "$worker" "$server" "$session"; do
        [[ -n "$pid" ]] || continue
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    if (( status != 0 )); then
        if compgen -G "$scratch/*.log" >/dev/null; then tail -n 40 "$scratch"/*.log >&2; fi
        if [[ -d "$scratch/state/frame-rust/logs" ]]; then
            tail -n 40 "$scratch/state/frame-rust/logs/"*.log >&2 || true
        fi
    fi
    rm -r -- "$scratch"
}
trap cleanup EXIT

if [[ ${1:-} == --manager ]]; then
    # No D-Bus service activation (in particular, no portal or Plasma processes).
    cat > "$scratch/bus.conf" <<'XML'
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
XML
    dbus-run-session --config-file="$scratch/bus.conf" -- "$script" --private-bus
    exit
fi

# Keep discovery of frame-rust-plasma-* sockets entirely inside this test.
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET
export XDG_RUNTIME_DIR="$scratch" XDG_CURRENT_DESKTOP=KDE XDG_SESSION_TYPE=wayland
export XDG_CONFIG_HOME="$scratch/config" XDG_DATA_HOME="$scratch/data" XDG_CACHE_HOME="$scratch/cache"
export HOME="$scratch/home" XDG_STATE_HOME="$scratch/state" PULSE_SERVER="unix:$scratch/no-pulse"
mkdir -p "$HOME" "$XDG_CONFIG_HOME/frame-rust" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME"
ln -s "$PWD/linux/plasma/io.github.frame_rust.wallpaper/contents/ui" "$scratch/ui"
cat > "$scratch/host.qml" <<'QML'
import QtQuick
import "ui" as Frame
Window {
    width: 320
    height: 180
    visible: true
    Frame.Display {
        id: display
        anchors.fill: parent
        connector: "DP-1"
    }
    readonly property bool showing: !!display.view?.surface?.hasContent && display.view.visible
    onShowingChanged: console.log(showing ? "frame-visible" : "frame-hidden")
    Connections {
        target: display.view?.surface ?? null
        function onDamaged() {
            if (display.view.surface.hasContent)
                console.log("frame-painted")
        }
    }
    Component.onCompleted: console.log("host-ready")
}
QML

# Count actual damage events on the selected view, including after resume.
host_log="$scratch/host.log"
worker_log="$scratch/worker.log"
count() { grep -Fc "$2" "$1" || true; }
wait_for() {
    local deadline=$((SECONDS + 15))
    until [[ -f "$1" ]] && (( $(count "$1" "$2") >= ${3:-1} )); do
        if (( SECONDS >= deadline )) || ! kill -0 "${server:-$session}" 2>/dev/null ||
            ! kill -0 "${worker:-$server}" 2>/dev/null; then
            echo "Plasma test failed waiting for $2" >&2
            exit 1
        fi
        sleep 0.05
    done
}
start_host() {
    : > "$host_log"
    QT_QPA_PLATFORM=offscreen QT_QUICK_BACKEND=software QT_FORCE_STDERR_LOGGING=1 \
        XDG_RUNTIME_DIR="$1" "$qml" "$scratch/host.qml" >"$host_log" 2>&1 &
    server=$!
    wait_for "$host_log" host-ready
}

# Prefer Mesa's software Vulkan driver when available.
if [[ -z "${VK_DRIVER_FILES:-}${VK_ICD_FILENAMES:-}" ]]; then
    for driver in /usr/share/vulkan/icd.d/lvp_icd{,.x86_64}.json; do
        if [[ -f "$driver" ]]; then export VK_DRIVER_FILES="$driver"; break; fi
    done
fi
if [[ ${1:-} == --mirror ]]; then
    command -v ffmpeg >/dev/null || { echo 'The mirror test requires ffmpeg.' >&2; exit 2; }
    export DBUS_SESSION_BUS_ADDRESS="unix:path=$scratch/no-bus" DBUS_SYSTEM_BUS_ADDRESS="unix:path=$scratch/no-bus"
    ffmpeg -nostdin -loglevel error -f lavfi -i testsrc2=size=640x360:rate=15:duration=3 \
        -an -c:v mpeg4 -threads 1 -q:v 3 "$scratch/pattern.mp4"
    # Both windows must share the same QML engine and private Wayland display.
    cat > "$scratch/host.qml" <<'QML'
import QtQuick
import "ui" as Frame
QtObject {
    component ScreenWindow: Window {
        id: win
        required property string connector
        property int sharedFrames: 0
        property int separateFrames: 0
        visible: true
        Frame.Display {
            id: display
            anchors.fill: parent
            connector: win.connector
        }
        property Connections stats: Connections {
            target: display.view?.surface ?? null
            function onDamaged() {
                const view = display.view
                if (!view.visible || !view.surface?.hasContent)
                    return
                const size = view.surface.bufferSize
                if (view.x !== 0 || view.y !== 0 || view.width !== win.width || view.height !== win.height) {
                    console.error("View does not fill", win.connector, view.x, view.y, view.width, view.height)
                    Qt.exit(1)
                    return
                }
                console.log("mirror-frame", win.connector, size.width, size.height)
                // Change the aspect ratio and restore it. Both transitions must
                // keep the existing windows painting with the right buffer sizes.
                if (win.connector === "DP-1") {
                    if (size.width === 640 && size.height === 360) {
                        if (++win.sharedFrames === 10)
                            Qt.callLater(() => win.height = 200)
                        if (win.separateFrames >= 5)
                            console.log("mirroring-restored")
                    } else if (size.width === 320 && size.height === 200) {
                        if (++win.separateFrames === 5)
                            Qt.callLater(() => win.height = 180)
                    }
                }
            }
        }
    }
    property ScreenWindow small: ScreenWindow { width: 320; height: 180; connector: "DP-1" }
    property ScreenWindow large: ScreenWindow { width: 640; height: 360; connector: "DP-2" }
    Component.onCompleted: console.log("host-ready")
}
QML
    start_host "$scratch"
    # No settings file or single-decode flag. This must work by default.
    FRAME_LOG=frame_video=info "$tools" run-video "$scratch/pattern.mp4" \
        --no-pause --no-tray --seconds 30 >"$worker_log" 2>&1 &
    worker=$!
    wait_for "$worker_log" 'Plasma: one decoder for 2 displays'
    wait_for "$host_log" 'mirror-frame DP-1 640 360' 5
    wait_for "$host_log" 'mirror-frame DP-2 640 360' 5
    wait_for "$host_log" 'mirror-frame DP-1 320 200' 5
    wait_for "$worker_log" 'Plasma: one decoder for 2 displays' 2
    wait_for "$host_log" 'mirroring-restored' 5
    kill -INT "$worker"
    wait "$worker"
    worker=
    echo 'Plasma mirror test passed. Both views filled their windows and switched between shared and separate players.'
    exit 0
fi

if [[ ${1:-} == --private-bus ]]; then
    manager=${FRAME_UI_BIN:-${CARGO_TARGET_DIR:-target}/debug/frame-ui}
    [[ -x "$manager" ]] || { echo "Build frame-ui first: $manager is missing" >&2; exit 2; }
    export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" GDK_BACKEND=wayland
    # A separate display stands in for KWin. Its socket is outside the directory
    # the manager scans for the wallpaper plugin, so it only provides monitor info.
    mkdir -m 700 "$scratch/kwin"
    host_log="$scratch/kwin.log"
    start_host "$scratch/kwin"
    session=$server
    server=
    for socket in "$scratch"/kwin/frame-rust-plasma-*; do
        if [[ -S "$socket" ]]; then export WAYLAND_DISPLAY="$socket"; break; fi
    done
    [[ -S "${WAYLAND_DISPLAY:-}" ]]
    host_log="$scratch/host.log"
    mkdir "$scratch/scene"
    cat > "$scratch/scene/scene.json" <<'JSON'
{"general":{"orthogonalprojection":{"width":64,"height":64},"clearcolor":"0.1 0.2 0.3"},"objects":[]}
JSON
    config="$XDG_CONFIG_HOME/frame-rust/settings.json"
    cat > "$config" <<JSON
{"monitors":{"DP-1":{"wallpaper_path":"$scratch/scene"}},"muted":true,"target_fps":15,
 "global_hotkeys_enabled":false,"check_for_updates":false,"start_with_windows":false}
JSON
    log="$XDG_STATE_HOME/frame-rust/logs/frame-rust.log"
    "$manager" --minimized --seconds 60 --config "$config" >"$scratch/manager.log" 2>&1 &
    worker=$!
    # Wait until discovery has actually started before exposing the first plugin.
    for ((attempt=0; attempt<150; attempt++)); do
        if grep -qsx frame-setup /proc/"$worker"/task/*/comm; then break; fi
        kill -0 "$worker"
        sleep 0.05
    done
    grep -qsx frame-setup /proc/"$worker"/task/*/comm
    start_host "$scratch"
    wait_for "$host_log" frame-visible
    wait_for "$host_log" frame-painted
    kill "$server"
    wait "$server" 2>/dev/null || true
    server=
    wait_for "$log" 'Plasma wallpaper outputs changed' 2
    start_host "$scratch"
    wait_for "$host_log" frame-visible
    wait_for "$host_log" frame-painted
    kill "$worker"
    wait "$worker" 2>/dev/null || true
    worker=
    wait_for "$host_log" frame-hidden

    # A ready plugin must not override an explicit --no-resume.
    mv "$log" "$scratch/recovery.log"
    "$manager" --minimized --seconds 3 --no-resume --config "$config" >>"$scratch/manager.log" 2>&1 &
    worker=$!
    wait "$worker"
    worker=
    if ! grep -Fq 'Plasma wallpaper outputs changed' "$log" || (( $(count "$host_log" frame-visible) != 1 )); then
        echo 'The second manager did not detect the display or ignored --no-resume.' >&2
        exit 1
    fi
    if grep -Fq frame-visible "$scratch/kwin.log"; then
        echo 'A wallpaper appeared on the session display.' >&2
        exit 1
    fi
    echo 'Plasma manager test passed. Late plugin startup, restart and --no-resume all worked.'
    exit
fi

start_host "$scratch"
mkfifo "$scratch/control"
exec 3<>"$scratch/control"
FRAME_PAUSE_STDIN=1 FRAME_LOG=frame_desktop_host=info \
    "$tools" run-color --monitor DP-1 --fps 15 --no-pause --seconds 30 \
    <"$scratch/control" >"$worker_log" 2>&1 &
worker=$!
wait_for "$host_log" frame-visible
wait_for "$host_log" frame-painted 3
printf '\001' >&3
wait_for "$worker_log" '"DP-1": Manual'
# Allow any buffer already in transit to reach Qt before sampling.
sleep 0.2
paused=$(count "$host_log" frame-painted)
sleep 0.5
if (( $(count "$host_log" frame-painted) != paused )); then
    echo 'The paused worker kept painting.' >&2
    exit 1
fi
printf '\000' >&3
wait_for "$host_log" frame-painted "$((paused + 3))"
if grep -Fq frame-hidden "$host_log"; then
    echo 'The wallpaper disappeared during pause or resume.' >&2
    exit 1
fi
kill -INT "$worker"
wait "$worker"
worker=
wait_for "$host_log" frame-hidden
echo 'Plasma offscreen test passed. The wallpaper stayed visible through pause and resumed painting.'
