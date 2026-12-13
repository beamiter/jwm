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
key=/etc/jwm-relay/relay.key
binary=/usr/local/libexec/jwm-remote-relay
[[ -f jwm-remote && -f $unit ]] || fail "place jwm-remote and $unit beside this script"
[[ ! -L $key ]] || fail "refusing a symbolic link at $key"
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
install -D -m 0755 jwm-remote "$binary"
install -m 0644 "$unit" "/etc/systemd/system/$unit"
systemctl daemon-reload
systemctl enable "$unit"
systemctl restart "$unit"
systemctl --no-pager status "$unit"
