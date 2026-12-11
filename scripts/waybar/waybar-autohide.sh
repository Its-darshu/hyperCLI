#!/usr/bin/env bash
# Reveal waybar smoothly as an overlay when the cursor touches the screen edge (top or bottom);
# hide it smoothly otherwise without reserving exclusive space or shrinking windows.
# Supports sticky pinning via /run/user/<uid>/waybar-pinned, popup holds via
# /run/user/<uid>/waybar-popup-pin, and top/bottom position toggling.
#
# Uses explicit idempotent Waybar signals: SIGUSR2 = show, SIGUSR1 = hide.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
reveal_margin=1     # reveal only when cursor hits the absolute screen edge (bottom=1079, top=0)
hide_margin=80      # hide when cursor moves beyond this many px from the active edge
poll=0.10           # seconds between cursor checks
runtime_dir="${XDG_RUNTIME_DIR:-/tmp}"
pinned_file="$runtime_dir/waybar-pinned"
popup_pin_file="$runtime_dir/waybar-popup-pin"
pid_file="$runtime_dir/waybar-autohide.pid"
waybar_config="${XDG_CONFIG_HOME:-$HOME/.config}/waybar/config"

# Save PID for signaling and clean up on exit
echo $$ > "$pid_file"
cleanup() {
    rm -f "$pid_file"
    exit 0
}
trap cleanup INT TERM
trap 'rm -f "$pid_file"' EXIT

find_slide_lib() {
    local cfg_dir="${XDG_CONFIG_HOME:-$HOME/.config}/hypr/scripts/waybar"
    for candidate in \
        "$SCRIPT_DIR/libwaybar_slide.so" \
        "$cfg_dir/libwaybar_slide.so" \
        "$SCRIPT_DIR/../../target/release/libwaybar_slide.so"; do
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

screen_height() {
    hyprctl monitors -j 2>/dev/null \
        | jq -r 'first(.[] | select(.focused)) // .[0] | (.height / .scale) | floor'
}

get_position() {
    if grep -q '"position": *"top"' "$waybar_config" 2>/dev/null; then
        echo "top"
    else
        echo "bottom"
    fi
}

sync_visible_from_config() {
    if grep -qE '"start_hidden"[[:space:]]*:[[:space:]]*true' "$waybar_config" 2>/dev/null; then
        visible=0
    else
        visible=1
    fi
}

# Guarantee autohide starts in non-exclusive overlay mode (prevents post-reboot exclusive leak)
if [ ! -f "$pinned_file" ] && [ -f "$waybar_config" ]; then
    sed -i -E 's/"exclusive"[[:space:]]*:[[:space:]]*true/"exclusive": false/g' "$waybar_config"
    sed -i -E 's/"start_hidden"[[:space:]]*:[[:space:]]*false/"start_hidden": true/g' "$waybar_config"
fi

pkill -x waybar 2>/dev/null || true
for _ in {1..15}; do
    pgrep -x waybar >/dev/null || break
    sleep 0.05
done
launch_waybar
for _ in {1..30}; do
    pgrep -x waybar >/dev/null && break
    sleep 0.1
done
sleep 0.2

sync_visible_from_config
last_pid=$(pgrep -x waybar | head -1)
sh=$(screen_height)
pos_mode=$(get_position)
pid_check_counter=0

# Handle USR2 signal to instantly sync pin, popup-hold, or position state
forced_check=0
trap "forced_check=1" USR2

while true; do
    if [ "$forced_check" -eq 0 ]; then
        sleep "$poll"
    else
        forced_check=0
        pos_mode=$(get_position)
        cur_pid=$(pgrep -x waybar 2>/dev/null | head -n 1)
        if [ -n "$cur_pid" ] && [ "$cur_pid" != "$last_pid" ]; then
            last_pid="$cur_pid"
            sync_visible_from_config
        fi
    fi

    # Verify Waybar is running without spawning subshells/processes on every tick.
    # kill -0 is a fast shell builtin syscall.
    if [ -z "$last_pid" ] || ! kill -0 "$last_pid" 2>/dev/null; then
        cur_pid=$(pgrep -x waybar 2>/dev/null | head -n 1)
        [ -z "$cur_pid" ] && continue

        # Waybar restarted — sync state variables with actual config value
        sleep 0.3
        sync_visible_from_config
        pos_mode=$(get_position)
        last_pid="$cur_pid"
        continue
    fi

    # Deduplication guard: check once every ~6s instead of every tick
    pid_check_counter=$(( (pid_check_counter + 1) % 60 ))
    if [ "$pid_check_counter" -eq 0 ]; then
        readarray -t all_wbs < <(pgrep -x waybar 2>/dev/null)
        if [ "${#all_wbs[@]}" -gt 1 ]; then
            for ((i=0; i<${#all_wbs[@]}-1; i++)); do
                kill -9 "${all_wbs[$i]}" 2>/dev/null || true
            done
            last_pid="${all_wbs[-1]}"
        fi
    fi

    # Pinned or popup-hold state: keep Waybar visible
    if [ -f "$pinned_file" ] || [ -f "$popup_pin_file" ]; then
        if [ "$visible" -eq 0 ]; then
            pkill -SIGUSR2 -x waybar && visible=1
        fi
        continue
    fi

    # Parse cursorpos directly in Bash without spawning jq
    pos=$(hyprctl cursorpos 2>/dev/null)
    y="${pos#*, }"
    [ -z "$y" ] && continue
    [ -z "$sh" ] && sh=$(screen_height) && [ -z "$sh" ] && continue

    if [ "$pos_mode" = "top" ]; then
        if [ "$visible" -eq 0 ] && [ "$y" -le $((reveal_margin - 1)) ]; then
            pkill -SIGUSR2 -x waybar && visible=1
        elif [ "$visible" -eq 1 ] && [ "$y" -ge "$hide_margin" ]; then
            if [ ! -f "$pinned_file" ] && [ ! -f "$popup_pin_file" ]; then
                pkill -SIGUSR1 -x waybar && visible=0
            fi
        fi
    else
        reveal_at=$((sh - reveal_margin))
        hide_at=$((sh - hide_margin))

        if [ "$visible" -eq 0 ] && [ "$y" -ge "$reveal_at" ]; then
            pkill -SIGUSR2 -x waybar && visible=1
        elif [ "$visible" -eq 1 ] && [ "$y" -le "$hide_at" ]; then
            if [ ! -f "$pinned_file" ] && [ ! -f "$popup_pin_file" ]; then
                pkill -SIGUSR1 -x waybar && visible=0
            fi
        fi
    fi
done
