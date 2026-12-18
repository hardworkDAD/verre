# Called by the desktop over an authenticated SSH session, with a bundled binary on stdin.
set -eu
umask 077
port=$1
digest=$2
size=$3
mode=${4:-install}
[ "$mode" = install ] || [ "$mode" = replace ] || exit 23
[ "$(id -u)" -ne 0 ] || exit 23
[ "$(uname -s)" = Linux ] || exit 24
[ -n "${HOME:-}" ] && [ -d "$HOME" ] || exit 23
systemctl --user show-environment >/dev/null 2>&1 || exit 25
[ "$(loginctl show-user "$(id -u)" -p Linger --value 2>/dev/null)" = yes ] || exit 29
command -v verre >/dev/null 2>&1 && exit 26
command -v flock >/dev/null 2>&1 || exit 23

base=$HOME/.local/share/verre-desktop-managed/v1
unit=verre-desktop-managed.service
binary=$base/verre
[ ! -L "$base" ] && [ ! -L "$base/state" ] && [ ! -L "$binary" ] || exit 26
mkdir -p -- "$base/state"
# Serialize through verification, service changes, and any rollback.
[ ! -L "$base/.setup.lock" ] || exit 26
exec 9>"$base/.setup.lock"
flock -n 9 || exit 30

managed_unit() {
    [ "$(systemctl --user show "$unit" -p Transient --value 2>/dev/null)" = yes ] &&
        systemctl --user show "$unit" -p ExecStart --value 2>/dev/null |
        grep -Fq -- "argv[]=$binary serve --port $port --ssh-login ;" &&
        environment=$(systemctl --user show "$unit" -p Environment --value 2>/dev/null) &&
        case " $environment " in
            *" VERRE_HOME=$base/state "*) true ;;
            *) false ;;
        esac
}
launch() {
    systemd-run --user --quiet --collect --unit=verre-desktop-managed \
        --property=Type=exec --property=StandardOutput=null --property=Restart=on-failure --property=RestartSec=5s \
        --property=StartLimitIntervalSec=60 --property=StartLimitBurst=3 \
        --setenv="VERRE_HOME=$base/state" --setenv="PATH=$PATH" \
        "$binary" serve --port "$port" --ssh-login
}
ready() {
    # Asking the bundled CLI for a local SSH ticket confirms the new server owns the
    # private socket for this state directory and port. Never print the ticket.
    for delay in 1 1 1 1 1 1 1 1 1 1; do
        if systemctl --user is-active --quiet "$unit" &&
           VERRE_HOME="$base/state" "$binary" ssh-ticket --port "$port" >/dev/null 2>&1; then
            return 0
        fi
        sleep "$delay"
    done
    return 1
}

active=false
if [ "$mode" = replace ]; then
    lifecycle=$(systemctl --user show "$unit" -p ActiveState --value 2>/dev/null || :)
    case "$lifecycle" in
        active|inactive|failed) ;;
        activating|deactivating|reloading|refreshing|maintenance) exit 30 ;;
        *) exit 26 ;;
    esac
fi
if systemctl --user is-active --quiet "$unit"; then
    [ "$mode" = replace ] && managed_unit && [ -x "$binary" ] || exit 26
    active=true
fi

# Check whether an inactive path belongs to an unrelated unit. Inactive transient installs
# are commonly collected and in that case only the private managed binary remains.
if [ "$mode" = replace ] && [ "$active" = false ]; then
    state=$(systemctl --user show "$unit" -p LoadState --value 2>/dev/null || :)
    case "$state" in
        not-found) ;;
        loaded) managed_unit || exit 26 ;;
        *) exit 26 ;;
    esac
fi

tmp=$(mktemp "$base/.incoming.XXXXXX")
backup=
updated=false
started=false
cleanup() {
    if [ "$updated" = true ]; then
        # Replacing a running binary is atomic. Restore it if restart/readiness fails or
        # before completion when the connection was interrupted.
        if mv -fT -- "$backup" "$binary"; then
            if [ "$active" = true ]; then
                if managed_unit; then
                    systemctl --user reset-failed "$unit" >/dev/null 2>&1 || :
                    systemctl --user restart "$unit" >/dev/null 2>&1 || :
                elif [ "$(systemctl --user show "$unit" -p LoadState --value 2>/dev/null)" = not-found ]; then
                    launch >/dev/null 2>&1 || :
                fi
            elif [ "$started" = true ] && managed_unit; then
                systemctl --user stop "$unit" >/dev/null 2>&1 || :
            fi
        else
            # Retain the recovery copy if the filesystem prevents rollback.
            backup=
        fi
    fi
    rm -f -- "$tmp"
    [ -z "$backup" ] || rm -f -- "$backup"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
head -c "$size" > "$tmp"
actual=$(sha256sum < "$tmp")
[ "${actual%% *}" = "$digest" ] || exit 27
chmod 700 -- "$tmp"
if [ -e "$binary" ]; then
    [ -f "$binary" ] || exit 26
    actual=$(sha256sum < "$binary")
    if [ "${actual%% *}" != "$digest" ]; then
        [ "$mode" = replace ] || exit 26
        if [ "$active" = true ]; then
            managed_unit && systemctl --user is-active --quiet "$unit" || exit 26
        else
            # Refuse a manually launched Verre using the same home even on another port.
            lock=$base/state/core.lock
            [ ! -L "$lock" ] || exit 26
            exec 8>>"$lock"
            flock -n 8 || exit 26
        fi
        backup=$(mktemp "$base/.rollback.XXXXXX")
        cp -p -- "$binary" "$backup"
        trap '' HUP INT TERM
        mv -fT -- "$tmp" "$binary"
        updated=true
        trap 'exit 1' HUP INT TERM
        if [ "$active" = false ]; then
            flock -u 8
            exec 8>&-
        fi
    fi
elif ! ln -- "$tmp" "$binary"; then
    exit 26
fi

if [ "$active" = true ]; then
    # Identical bundle is a no-op; never restart existing work for the same binary.
    if [ "$updated" = true ]; then
        systemctl --user restart "$unit" || exit 28
    fi
else
    launch || exit 28
    started=true
fi
if [ "$mode" = replace ] && [ "$updated" = true ]; then
    ready || exit 28
    # Keep one recovery executable, not a growing history. Never touch the state tree.
    trap '' HUP INT TERM
    mv -fT -- "$backup" "$base/verre.previous" || exit 28
    updated=false
    backup=
    trap 'exit 1' HUP INT TERM
fi
printf 'verre-installed-v1\n'
