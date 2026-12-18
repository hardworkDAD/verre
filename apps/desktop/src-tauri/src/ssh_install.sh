# Called by the desktop over an authenticated SSH session, with a bundled binary on stdin.
set -eu
umask 077
port=$1
digest=$2
size=$3
[ "$(id -u)" -ne 0 ] || exit 23
[ "$(uname -s)" = Linux ] || exit 24
[ -n "${HOME:-}" ] && [ -d "$HOME" ] || exit 23
systemctl --user show-environment >/dev/null 2>&1 || exit 25
[ "$(loginctl show-user "$(id -u)" -p Linger --value 2>/dev/null)" = yes ] || exit 29
if command -v verre >/dev/null 2>&1 || systemctl --user is-active --quiet verre-desktop-managed.service; then
    exit 26
fi

base=$HOME/.local/share/verre-desktop-managed/v1
[ ! -L "$base" ] && [ ! -L "$base/state" ] || exit 26
mkdir -p -- "$base/state"
tmp=$(mktemp "$base/.incoming.XXXXXX")
trap 'rm -f -- "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
head -c "$size" > "$tmp"
actual=$(sha256sum < "$tmp")
[ "${actual%% *}" = "$digest" ] || exit 27
chmod 700 -- "$tmp"
if [ -e "$base/verre" ] || [ -L "$base/verre" ]; then
    [ -f "$base/verre" ] && [ ! -L "$base/verre" ] || exit 26
    actual=$(sha256sum < "$base/verre")
    [ "${actual%% *}" = "$digest" ] || exit 26
elif ! ln -- "$tmp" "$base/verre"; then
    exit 26
fi
if ! systemd-run --user --quiet --collect --unit=verre-desktop-managed \
    --property=Type=exec --property=StandardOutput=null --property=Restart=on-failure --property=RestartSec=5s \
    --property=StartLimitIntervalSec=60 --property=StartLimitBurst=3 \
    --setenv="VERRE_HOME=$base/state" --setenv="PATH=$PATH" \
    "$base/verre" serve --port "$port" --ssh-login; then
    exit 28
fi
printf 'verre-installed-v1\n'
