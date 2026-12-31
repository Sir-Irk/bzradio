#!/usr/bin/env bash
# Exercise run.sh against a local Git remote, a private tmux server and a
# stand-in executable. No bot credentials, Discord connection or Rust build.
set -euo pipefail
launcher=$(cd "$(dirname "$0")/.." && pwd)/run.sh
tmux_bin=$(command -v tmux)
tmp=$(mktemp -d)
cleanup() {
    "$tmux_bin" -S "$tmp/socket" kill-server 2>/dev/null || true
    rm -rf -- "$tmp"
}
trap cleanup EXIT
cd "$tmp"
unset TMUX TMUX_PANE
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export PATH="$tmp:$PATH" CARGO_BUILD_JOBS=1
cat > tmux <<EOF_TMUX
#!/bin/bash
exec "$tmux_bin" -f /dev/null -S "$tmp/socket" "\$@"
EOF_TMUX
cat > cargo <<'EOF_CARGO'
#!/bin/bash
set -eu
[[ $* == 'build --release --locked --jobs 1 --target-dir target' ]]
[[ ! -e fail-build ]] || exit 42
mkdir -p target/release
if ! cmp -s version target/version; then
    cp ../mock target/new
    mv target/new target/release/bzradio
    cp version target/version
fi
EOF_CARGO
chmod +x tmux cargo
cc -x c -o mock - <<'EOF_C'
#include <signal.h>
#include <stdio.h>
#include <unistd.h>
static void stop(int sig) { _exit(0); }
int main(int argc, char **argv) {
    signal(SIGINT, stop);
    FILE *log = fopen("starts", "a");
    fprintf(log, "%s %s\n", argv[1], argc > 2 ? argv[2] : "");
    fclose(log);
    puts("Ready as mock");
    for (;;) pause();
}
EOF_C

git init -q -b main origin
cp "$launcher" origin/
publish() {
    echo "$1" > origin/version
    git -C origin add run.sh version
    git -C origin -c user.name=Test -c user.email=test@example.com commit -qm "$1"
}
publish first
git clone -q origin 'test checkout'
repo="$tmp/test checkout"
echo dummy > "$repo/.discord-token"
echo dummy > "$repo/radio.json"
pid() { tmux list-panes -t bzradio -F '#{pane_pid}'; }

"$repo/run.sh" --mentions
first=$(pid)
[[ $(tmux display-message -p -t bzradio '#{session_attached}') == 0 ]]
"$repo/run.sh"
[[ $(pid) == "$first" && $(wc -l < "$repo/starts") == 1 ]]
if flock -n "$repo" "$repo/run.sh"; then exit 1; fi
echo local-edit > "$repo/version"
if "$repo/run.sh"; then exit 1; fi
[[ $(cat "$repo/version") == local-edit && $(pid) == "$first" ]]
echo first > "$repo/version"
publish second
touch "$repo/fail-build"
if "$repo/run.sh"; then exit 1; else [[ $? == 42 ]]; fi
[[ $(pid) == "$first" && -d /proc/$first ]]
rm "$repo/fail-build"
"$repo/run.sh"
[[ $(pid) != "$first" && ! -d /proc/$first ]]
[[ $(grep -c '^serve --mentions$' "$repo/starts") == 2 ]]
[[ $(cat "$repo/target/version") == second ]]

# Even a session with the right name and working directory must be safe.
"$tmp/tmux" kill-session -t bzradio
"$tmp/tmux" new-session -d -s bzradio -c "$repo" sleep 60
unrelated=$(pid)
if "$repo/run.sh"; then exit 1; fi
[[ $(pid) == "$unrelated" ]]
echo "Launcher checks passed."
