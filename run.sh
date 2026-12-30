#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

die() {
    echo "BZ Radio: $*" >&2
    exit 1
}

if (( $# > 1 )) || [[ $# == 1 && $1 != --mentions ]]; then
    die "Usage: ./run.sh [--mentions]"
fi

for tool in git cargo flock pgrep ffmpeg ffprobe; do
    command -v "$tool" >/dev/null || die "Install $tool before starting the bot."
done

# Hold the checkout lock through the update, build and running bot.
exec 9<.
flock -n 9 || die "Already starting or running in this checkout."
for pid in $(pgrep -x bzradio); do
    if [[ /proc/$pid/cwd -ef . ]]; then
        die "Already running in this checkout (PID $pid)."
    fi
done

[[ -s .discord-token ]] || die "Save the bot token in .discord-token and run chmod 600 .discord-token."
[[ -s radio.json ]] || die "Copy radio.example.json to radio.json and set the server and channel IDs."

[[ $(git branch --show-current) == main ]] || die "Switch to the main branch first."
git diff --quiet HEAD -- || die "Commit or stash changes to tracked files before updating."

# Parse the full startup sequence before Git can replace this script.
start_station() {
    echo "Checking origin/main for updates..."
    git fetch origin refs/heads/main
    git merge-base --is-ancestor HEAD FETCH_HEAD ||
        die "Local main has commits outside origin/main. Reconcile them before starting."
    git merge --ff-only FETCH_HEAD

    echo "Building and starting BZ Radio..."
    exec cargo run --release --locked --jobs "${CARGO_BUILD_JOBS:-2}" -- serve "$@"
}

start_station "$@"
