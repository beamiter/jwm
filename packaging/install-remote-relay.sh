#!/usr/bin/env bash
# Install from a private staging directory on a systemd server.
set -euo pipefail

fail() {
    printf 'install-remote-relay: %s\n' "$*" >&2
    exit 1
}

(( EUID == 0 )) || fail "run with sudo on the relay server"
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
unit=jwm-remote-relay.service
service=/etc/systemd/system/$unit
key=/etc/jwm-relay/relay.key
routes=/etc/jwm-relay/phones.toml
binary=/usr/local/libexec/jwm-remote-relay
[[ -f jwm-remote && -f $unit ]] || fail "place jwm-remote and $unit beside this script"
[[ ! -L $key && ( ! -e $key || -f $key ) ]] || fail "expected a regular file at $key"
[[ ! -L $routes && ( ! -e $routes || -f $routes ) ]] || fail "expected a regular file at $routes"
[[ ! -L $service && ( ! -e $service || -f $service ) ]] || fail "refusing to replace $service"
[[ ! -L $binary && ( ! -e $binary || -f $binary ) ]] || fail "refusing to replace $binary"
if [[ -f $key ]]; then
    if [[ -e relay.key ]] && ! cmp -s -- relay.key "$key"; then
        fail "the uploaded relay.key differs from $key; rotate keys explicitly"
    fi
else
    [[ -f relay.key && ! -L relay.key ]] || fail "upload relay.key for the first install"
    if [[ $(wc -c < relay.key) != 65 ]] || ! LC_ALL=C grep -Eq '^[0-9a-fA-F]{64}$' relay.key; then
        fail "use a relay.key created by jwm-remote keygen"
    fi
fi

if ! id -u jwm-relay >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --home-dir /nonexistent \
        --shell /usr/sbin/nologin jwm-relay
fi
[[ $(id -u jwm-relay) != 0 && $(id -gn jwm-relay) == jwm-relay ]] ||
    fail "expected an unprivileged jwm-relay user and group"
install -d -o root -g jwm-relay -m 0750 /etc/jwm-relay
if [[ ! -f $key ]]; then
    install -o jwm-relay -g jwm-relay -m 0600 relay.key "$key"
fi
if [[ ! -f $routes ]]; then
    install -o root -g jwm-relay -m 0640 /dev/stdin "$routes" <<'TOML'
[phones]
# "home" = "0.0.0.0:8443"
# "office" = "0.0.0.0:8444"
TOML
fi

# Test the replacement under the service account before disturbing a running
# relay. The private upload directory need not be accessible to that account.
mkdir -p -- "${binary%/*}"
staged=$(mktemp "$binary.XXXXXXXX")
backup=$(mktemp -d "$binary.previous.XXXXXXXX")
keep_backup=false
cleanup() {
    rm -f -- "$staged"
    if $keep_backup; then
        printf 'Saved previous files in %s. Check systemctl status %s before retrying.\n' "$backup" "$unit" >&2
        return
    fi
    rm -f -- "$backup/binary" "$backup/unit"
    rmdir -- "$backup"
}
trap cleanup EXIT
install -m 0755 jwm-remote "$staged"
runuser -u jwm-relay -- "$staged" relay --listen 0.0.0.0:48221 \
    --relay-key-file "$key" --phone-routes-file "$routes" --check-config

# A drop-in may override ExecStart, including the key, listener and fixed
# phone IDs. Check the actual argument vector without evaluating shell text.
previous_pid=$(systemctl show "$unit" -p MainPID --value 2>/dev/null || :)
running=false
if [[ $previous_pid =~ ^[1-9][0-9]*$ ]]; then
    running=true
    mapfile -d '' -t active < "/proc/$previous_pid/cmdline"
    [[ ${active[0]:-} == "$binary" && ${active[1]:-} == relay ]] ||
        fail "custom service executable, check systemctl cat $unit and upgrade it separately"
    runuser -u jwm-relay -- "$staged" "${active[@]:1}" --check-config
fi

if [[ -f $binary ]]; then cp -p -- "$binary" "$backup/binary"; fi
if [[ -f $service ]]; then cp -p -- "$service" "$backup/unit"; fi
if [[ -f $backup/binary || -f $backup/unit ]]; then keep_backup=true; fi
if [[ ! -e $service ]] || cmp -s -- "$unit" "$service" ||
   cmp -s -- "$service" <(sed -e '/^ExecReload=/d' -e 's/ --phone-routes-file .*//g' "$unit"); then
    install -m 0644 "$unit" "$service"
else
    printf 'Preserving customized %s. Check ExecStart and ExecReload before using phone reload.\n' "$service"
fi
mv -fT -- "$staged" "$binary"

check_running() {
    # Type=exec succeeds before the listener has bound. Catch an immediate
    # failure during the service's five-second restart delay.
    sleep 1
    systemctl is-active --quiet "$unit"
}
if ! systemctl daemon-reload || ! systemctl restart "$unit" || ! check_running; then
    systemctl stop "$unit" || :
    if [[ -f $backup/binary ]]; then
        # Keep a complete backup until the old service is healthy again.
        cp -p -- "$backup/binary" "$staged"
        mv -fT -- "$staged" "$binary"
        if [[ -f $backup/unit ]]; then
            cp -p -- "$backup/unit" "$service"
        else
            rm -f -- "$service"
        fi
        systemctl daemon-reload
        if $running && { ! systemctl start "$unit" || ! check_running; }; then
            fail "the previous files are back but the service did not recover. Check journalctl -u $unit"
        fi
        keep_backup=false
        fail "upgrade failed, restored the previous program and unit. Check journalctl -u $unit"
    fi
    fail "relay did not start. Check journalctl -u $unit"
fi
keep_backup=false
systemctl enable "$unit"
systemctl --no-pager status "$unit"
if [[ $(systemctl show "$unit" -p ExecStart --value) != *--phone-routes-file* ]]; then
    printf 'Custom ExecStart preserved. Phone routes still use the existing flags. Check systemctl cat %s before switching to %s.\n' "$unit" "$routes"
fi
