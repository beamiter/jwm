#!/usr/bin/env bash
# Build an ephemeral Debian/Ubuntu amd64 initramfs. Invoked from a new
# private directory by test-virtual-kms.py, with absolute input paths.
set -euo pipefail
export LC_ALL=C
kernel=$1
binaries=$2
client=$3
prefix=$4
mkdir root
mkdir -p root/{bin,sbin,etc,run,dev,sys,proc,tmp/.X11-unix,root,pics,lib64,lib/x86_64-linux-gnu,usr/{bin,share,lib/udev/rules.d}}
chmod 1777 root/tmp{,/.X11-unix}
cp -L /usr/bin/{busybox,udevadm} "$binaries"/{jwm,jwm-tool} \
    "$prefix"/usr/sbin/seatd "$prefix"/usr/bin/wlr-randr root/bin/
cp -L "$client" root/bin/native_shell_client
cp -L /usr/bin/{Xwayland,xkbcomp} root/usr/bin/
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
for driver in virtio-gpu virtio_input; do
    modprobe --set-version="$kernel" --show-depends "$driver" | awk '/^insmod/ {print $2}' |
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
cp -L --parents "$lib"/{libgbm.so.1,libEGL.so.1,libEGL_mesa.so.0,libGLESv2.so.2,libwayland-server.so.0,libwayland-client.so.0,libxkbcommon.so.0,libfontconfig.so.1,dri/{swrast,kms_swrast,virtio_gpu}_dri.so} root/
if [[ -f $lib/gbm/dri_gbm.so ]]; then cp -L --parents "$lib"/gbm/dri_gbm.so root/; fi
for f in "$lib"/libgallium-*.so; do
    if [[ -f $f ]]; then cp -L --parents "$f" root/; fi
done
for elf in root/bin/{jwm,jwm-tool,native_shell_client,udevadm,seatd,wlr-randr} root/usr/bin/* root"$lib"/{*.so*,dri/*.so}; do
    ldd "$elf" | awk '{for(i=1;i<=NF;i++) if ($i ~ "^/") print $i}'
done | sort -u > libraries
while read -r f; do cp -L --parents "$f" root/; done < libraries
install -m 755 "$(dirname "$0")/init" root/init
touch root/jwm-test-guest
(cd root && find . -print0 | cpio --quiet --null -o --format=newc -R 0:0) |
    zstd -q --fast=2 -T3 -o initrd.zst
