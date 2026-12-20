#!/usr/bin/env bash
# Verify the real installer in an ephemeral filesystem and network namespace.
# Requires bubblewrap, user namespaces and systemd-analyze. Never use sudo.
set -euo pipefail
binary=$(realpath -- "${1:?Usage: test-remote-relay-install.sh path/to/jwm-remote}")
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
[[ -x $binary ]] || { echo "expected an executable jwm-remote" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -f -- "$work/legacy" "$work/jwm-remote-relay.service"; rmdir -- "$work"' EXIT
dirs=(/usr /lib /lib64 /bin /sbin)
args=()
for d in "${dirs[@]}"; do args+=(--ro-bind-try "$d" "$d"); done
sed -e '/^ExecReload=/d' -e 's/ --phone-routes-file .*//g' packaging/jwm-remote-relay.service > "$work/legacy"
sed "s|/usr/local/libexec/jwm-remote-relay|$binary|g" packaging/jwm-remote-relay.service > "$work/jwm-remote-relay.service"
SYSTEMD_UNIT_PATH="$work:/lib/systemd/system:/usr/lib/systemd/system" \
    systemd-analyze verify "$work/jwm-remote-relay.service"
bwrap --unshare-all --die-with-parent --new-session --uid 0 --gid 0 "${args[@]}" \
    --ro-bind "$PWD/packaging" /packaging --ro-bind "$binary" /jwm-remote --ro-bind "$work/legacy" /legacy \
    --tmpfs /usr/local --proc /proc --dev /dev --tmpfs /tmp --tmpfs /etc --tmpfs /stage --chdir /stage --clearenv \
    --setenv PATH /usr/local/bin:/usr/sbin:/usr/bin:/bin --setenv HOME /tmp -- bash -eu <<'SANDBOX'
# The namespace maps one UID. Use command stubs for account and service
# operations. All files and a real isolated relay process live in this namespace.
mkdir -p /usr/local/bin /etc/systemd/system
printf 'root:x:0:0:Root:/tmp:/bin/sh\njwm-relay:x:0:0:JWM:/tmp:/bin/false\n' >/etc/passwd
printf 'root:x:0:\njwm-relay:x:0:\n' >/etc/group
cat >/usr/local/bin/id <<'FAKE'
#!/bin/bash
case "$1" in
-u) echo 101;;
-gn) echo jwm-relay;;
*) exit 1;;
esac
FAKE
cat >/usr/local/bin/systemctl <<'FAKE'
#!/bin/bash
echo "$*" >> /tmp/systemctl.log
case "$1" in
  show)
    if [[ $4 == MainPID ]]; then cat /tmp/pid 2>/dev/null || echo 0
    else grep '^ExecStart=' /etc/systemd/system/jwm-remote-relay.service; fi;;
  is-active) [[ ! -e /tmp/fail ]];;
  start) if [[ ! -e /tmp/fail-restore ]]; then rm -f -- /tmp/fail; fi;;
esac
FAKE
cat >/usr/local/bin/runuser <<'FAKE'
#!/bin/bash
[[ $1 == -u && $2 == jwm-relay && $3 == -- ]] || exit 1
shift 3
exec "$@"
FAKE
chmod +x /usr/local/bin/*
cp /packaging/{install-remote-relay.sh,jwm-remote-relay.service} /stage
cp /jwm-remote .
unit=/etc/systemd/system/jwm-remote-relay.service
routes=/etc/jwm-relay/phones.toml
run() { bash ./install-remote-relay.sh; }
reject() { if run; then echo 'Expected rejection'; exit 1; fi; }
reject
./jwm-remote keygen --output relay.key
run
cmp -s "$unit" jwm-remote-relay.service
cmp -s relay.key /etc/jwm-relay/relay.key
[[ $(stat -c %a /etc/jwm-relay/relay.key) == 600 ]]
[[ $(stat -c %a "$routes") == 640 ]]
cp "$routes" /tmp/original
echo '"office" = "0.0.0.0:8445"' >> "$routes"
cp "$routes" /tmp/old
mv relay.key /tmp/key
cp /legacy "$unit"
run
cmp -s "$unit" jwm-remote-relay.service
cmp -s "$routes" /tmp/old
cmp -s /tmp/key /etc/jwm-relay/relay.key
sed '/^ExecStart=/s/$/ --phone-id office --phone-listen 0.0.0.0:8445/' /legacy >"$unit"
cp "$unit" /tmp/custom
run
cmp -s "$unit" /tmp/custom

# A custom running service must also pass preflight with its fixed IDs.
binary=/usr/local/libexec/jwm-remote-relay
"$binary" relay --listen 0.0.0.0:0 --relay-key-file /etc/jwm-relay/relay.key --phone-id live --phone-listen 0.0.0.0:8447 --phone-routes-file "$routes" &
live=$!
echo "$live" > /tmp/pid
sleep 0.2
kill -0 "$live"
echo '"live" = "0.0.0.0:8449"' >> "$routes"
reject
kill -0 "$live"
cmp -s "$unit" /tmp/custom
cp /tmp/old "$routes"

# Mark the previous ELF so that a failed restart can prove rollback.
cp /jwm-remote /tmp/prior
printf 'prior build' >> /tmp/prior
mv "$binary" /tmp/retained
cp /tmp/prior "$binary"
chmod 755 "$binary"
cp /legacy "$unit"
chmod 640 "$unit"
touch /tmp/fail
reject
cmp -s "$unit" /legacy
[[ $(stat -c %a "$unit") == 640 ]]
cmp -s "$binary" /tmp/prior
grep -qx 'start jwm-remote-relay.service' /tmp/systemctl.log
[[ ! -e /tmp/fail ]]
! compgen -G "$binary.previous.*" >/dev/null

# Failed rollback needs an actionable error and intact recovery files.
touch /tmp/fail /tmp/fail-restore
reject 2>/tmp/errors
grep -q 'service did not recover' /tmp/errors
prior=( "$binary".previous.* )
[[ ${#prior[@]} == 1 && -d ${prior[0]} ]]
grep -Fq "${prior[0]}" /tmp/errors
cmp "${prior[0]}/unit" /legacy
cmp "${prior[0]}/binary" /tmp/prior
rm /tmp/fail /tmp/fail-restore
kill "$live"
wait "$live"
cp /tmp/systemctl.log /tmp/expected
echo 'broken' >>"$routes"
reject
cmp /tmp/expected /tmp/systemctl.log
cp /tmp/old "$routes"
./jwm-remote keygen --output relay.key
reject
cmp /tmp/expected /tmp/systemctl.log
cmp /tmp/key /etc/jwm-relay/relay.key
mv "$routes" /tmp/last
ln -s /tmp/last "$routes"
reject
cmp /tmp/expected /tmp/systemctl.log
echo "Relay install, upgrade, key and override preservation, validation and rollback passed."
SANDBOX
