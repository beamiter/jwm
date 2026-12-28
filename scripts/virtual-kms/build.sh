#!/usr/bin/env bash
# Build an ephemeral Debian/Ubuntu amd64 initramfs. Invoked from a new
# private directory by test-virtual-kms.py, with absolute input paths.
set -euo pipefail
export LC_ALL=C
kernel=$1
binaries=$2
client=$3
prefix=${4%/}
kernel_root=${5:-/}
# An extracted kernel package may omit the host's /lib -> usr/lib link.
if [[ ! -d $kernel_root/lib/modules/$kernel && -d $kernel_root/usr/lib/modules/$kernel ]]; then
    kernel_root=${kernel_root%/}/usr
fi

guest_dependency() {
    local path=$1
    if [[ -f $prefix$path ]]; then
        printf '%s\n' "$prefix$path"
    else
        printf '%s\n' "$path"
    fi
}

mkdir root
mkdir -p root/{bin,sbin,etc,run,dev,sys,proc,tmp/.X11-unix,root,pics,lib64,lib/x86_64-linux-gnu,usr/{bin,share,lib/udev/rules.d}}
# Keep the runtime directory's ancestors private from other writers even
# when the build host uses a group-writable umask.
chmod 755 root root/run
chmod 1777 root/tmp{,/.X11-unix}
# Ubuntu 22.04's static BusyBox omits the base64 applet used by capture.
cp -L "$(guest_dependency /usr/bin/busybox)" /usr/bin/{udevadm,base64} "$binaries"/{jwm,jwm-tool} \
    "$prefix"/usr/sbin/seatd "$prefix"/usr/bin/wlr-randr root/bin/
client_elf=()
if [[ $client != - ]]; then
    client_elf=(root/bin/native_shell_client)
    cp -L "$client" "${client_elf[0]}"
fi
cp -L "$(guest_dependency /usr/bin/Xwayland)" /usr/bin/xkbcomp root/usr/bin/
if [[ ${6:-} == remote* ]]; then
    # Use the same font lookup as the desktop for real dialog geometry.
    cp -L "$(guest_dependency /usr/bin/fc-match)" root/usr/bin/
fi
if [[ ${6:-} == remote-resize ]]; then
    cp -L "$binaries/jwm-remote" /usr/bin/{Xvfb,xev,xwininfo} \
        "$(guest_dependency /usr/bin/xcompmgr)" root/usr/bin/
    install -m 644 "$(dirname "$0")/remote" "$(dirname "$0")/remote-resize" root/
elif [[ ${6:-} == remote || ${6:-} == remote-dual ]]; then
    cp -L "$binaries/jwm-remote" /usr/bin/{Xvfb,xdotool,xclip,curl,xev,xwininfo,xsetroot} root/usr/bin/
    if [[ $6 == remote ]]; then
        install -m 644 "$(dirname "$0")/remote-share" root/remote-share
        cc -O2 -Wall "$(dirname "$0")/cursor-probe.c" -o root/usr/bin/cursor-probe -lX11
    fi
    # Per-run test identity, used only on the networkless guest loopback.
    # The initramfs and key live under the runner's private temporary tree.
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
        -subj /CN=127.0.0.1 -addext subjectAltName=IP:127.0.0.1 \
        -keyout root/root/phone.key -out root/root/phone.crt
    chmod 600 root/root/phone.key
    cp -L "$(guest_dependency /usr/bin/wl-copy)" "$(guest_dependency /usr/bin/wl-paste)" root/usr/bin/
    install -m 644 "$(dirname "$0")/remote" root/remote
    install -m 644 "$(dirname "$0")/remote-dual" root/remote-dual
elif [[ ${6:-} == remote-pair ]]; then
    cp -L "$binaries/jwm-remote" "$(guest_dependency /usr/bin/wl-copy)" "$(guest_dependency /usr/bin/wl-paste)" root/usr/bin/
    install -m 644 "$(dirname "$0")/remote" "$(dirname "$0")/remote-pair" root/
    if [[ ${7:-} == --remote-audio ]]; then
        cp -L /usr/bin/{pacat,pactl,paplay,parec,pulseaudio} root/usr/bin/
        cp -L --parents /usr/lib/pulse-*/modules/{module-native-protocol-unix,module-null-sink}.so \
            /usr/lib/x86_64-linux-gnu/pulseaudio/*.so root/
        client_elf+=(root/usr/lib/pulse-*/modules/*.so)
        printf '000102030405060708090a0b0c0d0e0f\n' >root/etc/machine-id
        cc -O2 -Wall "$(dirname "$0")/remote-audio.c" -o root/usr/bin/remote-audio
        install -m 644 "$(dirname "$0")/remote-audio" root/
    fi
    # Only these two guests receive this one-use key in the private initrd.
    root/usr/bin/jwm-remote keygen --output root/root/test.key
fi
ln -s busybox root/bin/sh
ln -s udevadm root/bin/systemd-udevd
printf 'root:x:0:0:Guest:/root:/bin/sh\nnobody:x:65534:65534:Guest:/:/bin/false\n' > root/etc/passwd
printf 'root:x:0:\nvideo:x:44:\ninput:x:101:\nrender:x:109:\n' > root/etc/group
cp -a --parents /usr/share/{X11/xkb,glvnd/egl_vendor.d/50_mesa.json,fonts/truetype/dejavu,libdrm,libinput} /etc/fonts root
for rule in 50-udev-default 60-input-id 60-persistent-input 70-uaccess 71-seat 73-seat-late; do
    f=/usr/lib/udev/rules.d/$rule.rules
    if [[ -f $f ]]; then cp "$f" root/usr/lib/udev/rules.d; fi
done

# Read dependency paths only. Module loading happens exclusively in the VM.
: > root/modules
# A built-in driver produces no insmod lines.
drivers=(virtio-gpu virtio_input evdev)
if [[ ${6:-} == remote-pair ]]; then drivers+=(virtio_net); fi
if [[ ${6:-} == prime || ${6:-} == triple ]]; then drivers+=(cirrus); fi
for driver in "${drivers[@]}"; do
    modprobe -d "$kernel_root" --set-version="$kernel" --show-depends "$driver" | awk '/^insmod/ {print $2}' |
    while read -r name; do
        dest="/$(basename "$name" | sed -E 's/\.ko(\..*)?$/.ko/')"
        [[ -f root$dest ]] && continue
        case "$name" in
            *.zst) zstd -dqfc "$name" > "root$dest" ;;
            *.xz) xz -dc "$name" > "root$dest" ;;
            *.ko) cp "$name" "root$dest" ;;
            *) echo "Unsupported module $name" >&2; exit 1 ;;
        esac
        echo "$dest" >> root/modules
    done
done
lib=/usr/lib/x86_64-linux-gnu
cp -L --parents "$lib"/{libgbm.so.1,libEGL.so.1,libEGL_mesa.so.0,libwayland-server.so.0,libwayland-client.so.0,libxkbcommon.so.0,libfontconfig.so.1,dri/{swrast,kms_swrast,virtio_gpu}_dri.so} root/
cp -L "$(guest_dependency "$lib/libGLESv2.so.2")" "root$lib/"
if [[ -f $lib/gbm/dri_gbm.so ]]; then cp -L --parents "$lib"/gbm/dri_gbm.so root/; fi
for f in "$lib"/libgallium-*.so; do
    if [[ -f $f ]]; then cp -L --parents "$f" root/; fi
done
for elf in "${client_elf[@]}" root/bin/{jwm,jwm-tool,udevadm,base64,seatd,wlr-randr} root/usr/bin/* root"$lib"/{*.so*,dri/*.so}; do
    ldd "$elf" | awk '{for(i=1;i<=NF;i++) if ($i ~ "^/") print $i}'
done | sort -u > libraries
# BusyBox is usually static. A dynamically linked distribution build
# also needs its interpreter and shared dependencies in the guest.
if ldd root/bin/busybox > busybox-libraries 2>/dev/null; then
    awk '{for(i=1;i<=NF;i++) if ($i ~ "^/") print $i}' busybox-libraries >> libraries
fi
while read -r f; do
    # Guest ld.so cannot see the host's extracted tools prefix.
    if [[ -n $prefix && $f == "$prefix"/* ]]; then
        cp -L "$f" root/lib/x86_64-linux-gnu/
    else
        cp -L --parents "$f" root/
    fi
done < libraries
install -m 755 "$(dirname "$0")/init" root/init
touch root/jwm-test-guest
(cd root && find . -print0 | cpio --quiet --null -o --format=newc -R 0:0) |
    zstd -q --fast=2 -T3 -o initrd.zst
