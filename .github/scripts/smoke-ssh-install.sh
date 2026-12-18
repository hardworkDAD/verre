#!/usr/bin/env bash
set -euo pipefail
script=apps/desktop/src-tauri/src/ssh_install.sh
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
export PATH="$root/bin:$PATH" HOME="$root/home"
mkdir -p "$root/bin" "$HOME"
export INSTALL_CALLS="$root/starts"
for name in id uname systemctl loginctl systemd-run; do
    printf '#!/bin/sh\n' > "$root/bin/$name"
    chmod 700 "$root/bin/$name"
done
printf '%s\n' 'printf "1001\n"' >> "$root/bin/id"
printf '%s\n' 'printf "Linux\n"' >> "$root/bin/uname"
printf '%s\n' 'test "${TEST_MANAGER:-yes}" = yes && test "$*" = "--user show-environment"' >> "$root/bin/systemctl"
printf '%s\n' 'printf "%s\n" "${TEST_LINGER:-yes}"' >> "$root/bin/loginctl"
cat >> "$root/bin/systemd-run" <<'SH'
printf '%s\n' "$@" >> "$INSTALL_CALLS"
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
printf 'SSH bootstrap safety and launch checks passed\n'
