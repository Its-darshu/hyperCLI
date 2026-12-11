#!/usr/bin/env bash
# Toggle Waybar autohide pinning and exclusive space.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"

runtime_dir="${XDG_RUNTIME_DIR:-/tmp}"
pinned_file="$runtime_dir/waybar-pinned"
popup_pin_file="$runtime_dir/waybar-popup-pin"
pid_file="$runtime_dir/waybar-autohide.pid"
waybar_config="${XDG_CONFIG_HOME:-$HOME/.config}/waybar/config"
project_config="$REPO_DIR/waybar/config"

find_slide_lib() {
    local cfg_dir="${XDG_CONFIG_HOME:-$HOME/.config}/hypr/scripts/waybar"
    for candidate in \
        "$SCRIPT_DIR/libwaybar_slide.so" \
        "$cfg_dir/libwaybar_slide.so" \
        "$REPO_DIR/target/release/libwaybar_slide.so"; do
        if [ -f "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    return 1
}

launch_waybar() {
    local slide_lib
    if slide_lib="$(find_slide_lib)"; then
        hyprctl dispatch exec -- "env LD_PRELOAD='$slide_lib' waybar" >/dev/null 2>&1
    else
        hyprctl dispatch exec -- waybar >/dev/null 2>&1
    fi
}

rm -f "$popup_pin_file"

if [ -f "$pinned_file" ]; then
    rm -f "$pinned_file"
    # Switch to non-exclusive overlay and start hidden for smooth autohide
    for cfg in "$waybar_config" "$project_config"; do
        if [ -f "$cfg" ]; then
            sed -i -E 's/"exclusive"[[:space:]]*:[[:space:]]*true/"exclusive": false/g' "$cfg"
            sed -i -E 's/"start_hidden"[[:space:]]*:[[:space:]]*false/"start_hidden": true/g' "$cfg"
        fi
    done
    dunstify -a "Waybar" -i display-brightness "Waybar Autohide: Enabled" -t 1500
else
    touch "$pinned_file"
    # Switch to exclusive zone and start visible so windows don't overlap sticky waybar
    for cfg in "$waybar_config" "$project_config"; do
        if [ -f "$cfg" ]; then
            sed -i -E 's/"exclusive"[[:space:]]*:[[:space:]]*false/"exclusive": true/g' "$cfg"
            sed -i -E 's/"start_hidden"[[:space:]]*:[[:space:]]*true/"start_hidden": false/g' "$cfg"
        fi
    done
    dunstify -a "Waybar" -i display-brightness "Waybar Pinned: Sticky" -t 1500
fi

# Restart waybar cleanly FIRST so autohide daemon syncs to the new process without racing
pkill -x waybar 2>/dev/null || true
for _ in {1..20}; do
    pgrep -x waybar >/dev/null || break
    sleep 0.05
done
if pgrep -x waybar >/dev/null; then
    pkill -9 -x waybar 2>/dev/null || true
    sleep 0.05
fi

launch_waybar

for _ in {1..25}; do
    pgrep -x waybar >/dev/null && break
    sleep 0.05
done
sleep 0.15

# Now signal waybar-autohide.sh to sync PID and state immediately
if [ -f "$pid_file" ]; then
    autohide_pid=$(cat "$pid_file" 2>/dev/null || true)
    if [ -n "$autohide_pid" ] && kill -0 "$autohide_pid" 2>/dev/null; then
        kill -USR2 "$autohide_pid" 2>/dev/null || true
    fi
fi
