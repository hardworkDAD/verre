#!/usr/bin/env bash
set -euo pipefail
script=apps/desktop/src-tauri/src/ssh_install.sh
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
export PATH="$root/bin:$PATH" HOME="$root/home"
mkdir -p "$root/bin" "$HOME"
export INSTALL_CALLS="$root/starts"
for name in id uname systemctl loginctl systemd-run sleep; do
    printf '#!/bin/sh\n' > "$root/bin/$name"
    chmod 700 "$root/bin/$name"
done
printf '%s\n' 'printf "1001\n"' >> "$root/bin/id"
printf '%s\n' 'printf "Linux\n"' >> "$root/bin/uname"
printf '%s\n' 'exit 0' >> "$root/bin/sleep"
export FIXTURE_ACTIVE="$root/active" FIXTURE_HOME="$HOME/.local/share/verre-desktop-managed/v1"
cat >> "$root/bin/systemctl" <<'SH'
case "$*" in
    '--user show-environment') test "${TEST_MANAGER:-yes}" = yes ;;
    '--user is-active --quiet verre-desktop-managed.service') test -f "$FIXTURE_ACTIVE" ;;
    '--user show verre-desktop-managed.service -p ActiveState --value')
        if test -f "$FIXTURE_ACTIVE"; then echo active; else echo inactive; fi ;;
    '--user show verre-desktop-managed.service -p LoadState --value')
        if test -f "$FIXTURE_ACTIVE"; then echo loaded; else echo not-found; fi ;;
    '--user show verre-desktop-managed.service -p Transient --value')
        printf '%s\n' "${TEST_TRANSIENT:-yes}" ;;
    '--user show verre-desktop-managed.service -p Environment --value')
        printf 'VERRE_HOME=%s PATH=%s\n' "${TEST_STATE:-$FIXTURE_HOME/state}" "$PATH" ;;
    '--user show verre-desktop-managed.service -p ExecStart --value')
        printf '{ argv[]=%s/verre serve --port %s --ssh-login ; }\n' "$FIXTURE_HOME" "${TEST_PORT:-47600}" ;;
    '--user restart verre-desktop-managed.service')
        printf 'restart\n' >> "$INSTALL_CALLS"
        touch "$FIXTURE_ACTIVE"
        if grep -q BROKEN "$FIXTURE_HOME/verre"; then exit 1; fi ;;
    '--user stop verre-desktop-managed.service') rm -f "$FIXTURE_ACTIVE" ;;
    '--user reset-failed verre-desktop-managed.service') : ;;
    *) exit 1 ;;
esac
SH
printf '%s\n' 'printf "%s\n" "${TEST_LINGER:-yes}"' >> "$root/bin/loginctl"
cat >> "$root/bin/systemd-run" <<'SH'
printf '%s\n' "$@" >> "$INSTALL_CALLS"
touch "$FIXTURE_ACTIVE"
SH
export PAYLOAD="$root/verre-payload"
printf '#!/bin/sh\nexit 0\n' > "$PAYLOAD"
sum=$(sha256sum "$PAYLOAD" | cut -d' ' -f1)
size=$(wc -c < "$PAYLOAD")
base="$HOME/.local/share/verre-desktop-managed/v1"
attempt() {
    local want=$1 actual=0
    shift
    sh "$script" 47600 "$@" < "$PAYLOAD" || actual=$?
    [[ $actual == "$want" ]]
}

# A setup unable to survive logout makes no writes and starts nothing.
TEST_MANAGER=no attempt 25 "$sum" "$size"
TEST_LINGER=no attempt 29 "$sum" "$size"
[[ ! -e "$base" && ! -e "$INSTALL_CALLS" ]]
# A corrupt transfer is never executed or published.
attempt 27 "$(printf '%064d' 0)" "$size"
[[ ! -e "$base/verre" && ! -e "$INSTALL_CALLS" ]]
! find "$base" -name '.incoming.*' | grep .
# An existing PATH installation is untouched.
cp "$PAYLOAD" "$root/bin/verre"
chmod 700 "$root/bin/verre"
attempt 26 "$sum" "$size"
[[ ! -e "$base/verre" && ! -e "$INSTALL_CALLS" ]]
rm "$root/bin/verre"
# A verified file launches one user service with an isolated home and loopback serve arguments.
[[ $(attempt 0 "$sum" "$size") == verre-installed-v1 ]]
cmp "$PAYLOAD" "$base/verre"
grep -Fx -- '--unit=verre-desktop-managed' "$INSTALL_CALLS"
grep -Fx -- "--setenv=VERRE_HOME=$base/state" "$INSTALL_CALLS"
grep -Fx -- '--ssh-login' "$INSTALL_CALLS"
! grep -q -- '--remote' "$INSTALL_CALLS"
# Refuse to replace any file that doesn't match the packaged build.
printf 'different\n' > "$base/verre"
before=$(cat "$INSTALL_CALLS")
attempt 26 "$sum" "$size"
[[ $(cat "$base/verre") == different && $(cat "$INSTALL_CALLS") == "$before" ]]
# The wrong unit or port must not be restarted by an explicit replace.
printf '#!/bin/sh\n# OLD\nexit 0\n' > "$base/verre"
printf '#!/bin/sh\n# NEW\nexit 0\n' > "$PAYLOAD"
sum=$(sha256sum "$PAYLOAD" | cut -d' ' -f1)
size=$(wc -c < "$PAYLOAD")
TEST_TRANSIENT=no attempt 26 "$sum" "$size" replace
TEST_PORT=50000 attempt 26 "$sum" "$size" replace
TEST_STATE="$FIXTURE_HOME/state-other" attempt 26 "$sum" "$size" replace
attempt 27 "$(printf '%064d' 0)" "$size" replace
grep -Fx -- '# OLD' "$base/verre"
[[ $(cat "$INSTALL_CALLS") == "$before" ]]
mkdir -p "$base/state/attachments"
printf 'conversation sentinel\n' > "$base/state/chats"
printf 'attachment sentinel\n' > "$base/state/attachments/file"
# Active managed instance: explicit replace with a hashed bundle; same hash never restarts.
[[ $(attempt 0 "$sum" "$size" replace) == verre-installed-v1 ]]
cmp "$PAYLOAD" "$base/verre"
grep -Fx -- '# OLD' "$base/verre.previous"
before=$(cat "$INSTALL_CALLS")
[[ $(attempt 0 "$sum" "$size" replace) == verre-installed-v1 ]]
[[ $(cat "$INSTALL_CALLS") == "$before" ]]
# Broken new payload fails the restart and automatically reverts to the live previous binary.
printf '#!/bin/sh\n# BROKEN\nexit 1\n' > "$PAYLOAD"
sum=$(sha256sum "$PAYLOAD" | cut -d' ' -f1)
size=$(wc -c < "$PAYLOAD")
attempt 28 "$sum" "$size" replace
grep -Fx -- '# NEW' "$base/verre"
[[ -f "$FIXTURE_ACTIVE" ]]
# A successful service command is not sufficient: failure to acquire an SSH ticket reverts.
printf '#!/bin/sh\n# NO-TICKET\nexit 1\n' > "$PAYLOAD"
sum=$(sha256sum "$PAYLOAD" | cut -d' ' -f1)
size=$(wc -c < "$PAYLOAD")
attempt 28 "$sum" "$size" replace
grep -Fx -- '# NEW' "$base/verre"
[[ -f "$FIXTURE_ACTIVE" ]]
# An inactive unit cannot overwrite a separately running process on the same state.
rm "$FIXTURE_ACTIVE"
printf '#!/bin/sh\n# OFFLINE-UPGRADE\nexit 0\n' > "$PAYLOAD"
sum=$(sha256sum "$PAYLOAD" | cut -d' ' -f1)
size=$(wc -c < "$PAYLOAD")
(
    flock -n 7
    attempt 26 "$sum" "$size" replace
) 7>"$base/state/core.lock"
[[ $(attempt 0 "$sum" "$size" replace) == verre-installed-v1 ]]
cmp "$PAYLOAD" "$base/verre"
grep -Fx -- 'conversation sentinel' "$base/state/chats"
grep -Fx -- 'attachment sentinel' "$base/state/attachments/file"
! find "$base" -name '.incoming.*' -o -name '.rollback.*' | grep .
printf 'SSH bootstrap and managed upgrade safety checks passed\n'
