#!/usr/bin/env bash
set -euo pipefail
cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")"

die() {
    echo "BZ Radio: $*" >&2
    exit 1
}

foreground=false
if [[ ${1:-} == --foreground ]]; then
    foreground=true
    shift
fi
if (( $# > 1 )) || [[ $# == 1 && $1 != --mentions ]]; then
    die "Usage: ./run.sh [--foreground] [--mentions]"
fi

for tool in git cargo flock pgrep ffmpeg ffprobe; do
    command -v "$tool" >/dev/null || die "Install $tool before starting the bot."
done
if [[ $foreground == false ]]; then
    command -v tmux >/dev/null || die "Install tmux with sudo apt install tmux."
fi

# Serialize updates until the detached bot is running. Older foreground
# launchers also hold this lock, so they cannot be replaced by accident.
exec 9<.
flock -n 9 || die "Another update or foreground bot is running in this checkout."
[[ -s .discord-token ]] || die "Save the bot token in .discord-token and run chmod 600 .discord-token."
[[ -s radio.json ]] || die "Copy radio.example.json to radio.json and set the server and channel IDs."

binary=$PWD/target/release/bzradio
session=bzradio
running=
has_session() {
    tmux has-session -t "=$session" 2>/dev/null
}

# A managed session runs the bot directly as its only pane. Never send
# keystrokes to a shell or stop a different checkout just because names match.
bot_pid() {
    local pid exe
    pid=$(tmux list-panes -s -t "$session" -F '#{pane_pid}') || return 1
    [[ $pid =~ ^[0-9]+$ && /proc/$pid/cwd -ef . ]] || return 1
    exe=$(readlink "/proc/$pid/exe") || return 1
    [[ $exe == "$binary" || $exe == "$binary (deleted)" ]] || return 1
    printf '%s\n' "$pid"
}

if [[ $foreground == false ]] && has_session; then
    running=$(bot_pid) || die "The tmux session '$session' is not managed by this checkout. Left it untouched."
    mapfile -d '' -t args < "/proc/$running/cmdline"
    [[ ${args[1]:-} == serve ]] || die "Unexpected process in '$session'. Left it untouched."
    if [[ ${args[2]:-} == --mentions ]]; then
        set -- --mentions
    fi
fi
for pid in $(pgrep -x bzradio); do
    if [[ /proc/$pid/cwd -ef . && $pid != "$running" ]]; then
        die "Already running outside this launcher (PID $pid)."
    fi
done

[[ $(git branch --show-current) == main ]] || die "Switch to the main branch first."
git diff --quiet HEAD -- || die "Commit or stash changes to tracked files before updating."

# Parse the full startup sequence before Git can replace this script.
start_station() {
    echo "Checking origin/main for updates..."
    git fetch origin refs/heads/main
    git merge-base --is-ancestor HEAD FETCH_HEAD ||
        die "Local main has commits outside origin/main. Reconcile them before starting."
    git merge --ff-only FETCH_HEAD

    # Cargo replaces the release binary on a rebuild. Linux keeps the old
    # executable running until we have a successful build to replace it with.
    cargo build --release --locked --jobs "${CARGO_BUILD_JOBS:-2}" --target-dir target
    [[ -x $binary ]] || die "No release binary found."
    if [[ $foreground == true ]]; then
        exec "$binary" serve "$@"
    fi

    if [[ -n $running ]]; then
        [[ $(bot_pid) == "$running" ]] || die "The tmux session changed during the update. Run again."
        if [[ /proc/$running/exe -ef $binary && ${args[2]:-} == "${1:-}" ]]; then
            echo "BZ Radio is up to date and running in tmux. You can log out."
            return
        fi
        echo "Build succeeded. Stopping the previous bot gracefully..."
        kill -INT "$running"
        for ((i=0; i<200; i++)); do
            if [[ ! -d /proc/$running ]] && ! has_session; then
                break
            fi
            sleep 0.1
        done
        [[ ! -d /proc/$running ]] && ! has_session || die "Still stopping. No second bot started."
    fi

    # Only the launcher should hold the update lock, never the tmux server.
    tmux new-session -d -s "$session" -c "$PWD" env "PATH=$PATH" "$binary" serve "$@" 9<&-
    for ((i=0; i<30; i++)); do
        sleep 0.5
        has_session || die "Bot exited on startup. Use ./run.sh --foreground to see the error."
        if [[ $(tmux capture-pane -p -t "$session") == *"Ready as "* ]]; then
            echo "BZ Radio is ready in detached tmux. You can log out. Use .radio in Discord to start playback."
            return
        fi
    done
    echo "BZ Radio has not reported ready yet. Check with tmux attach -t $session" >&2
    return 1
}

start_station "$@"
