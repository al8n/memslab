#!/usr/bin/env bash
# Runs test binaries on a kernel of their own, in QEMU.
#
# Usage: ci/vm_run.sh <kernel> <test binary>...
#
# The binaries run one after another, as root, in a machine that has nothing
# but them and a static busybox, so they must be linked statically. The script
# fails if one of them fails, if one runs no test, or if the machine stops
# before the last one is over.
#
# On x86_64 the machine uses KVM if this one offers it. On arm64 it is always
# emulated, because the runners offer no KVM there. The emulated processor knows
# every page size.
set -euo pipefail

if [ "$#" -lt 2 ]; then
  echo "usage: $0 <kernel> <test binary>..." >&2
  exit 2
fi
kernel="$1"
shift

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
root="$work/root"
mkdir -p "$root"/{bin,dev,proc,sys,tmp,tests}
cp "$(command -v busybox)" "$root/bin/busybox"
number=0
for binary in "$@"; do
  number=$((number + 1))
  cp "$binary" "$root/tests/$(printf '%02d' "$number")-$(basename "$binary")"
done
cat > "$root/init" <<'INIT'
#!/bin/busybox sh
export PATH=/bin
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t tmpfs tmp /tmp
ifconfig lo up
uname -a
cd /tmp
failed=0
for test in /tests/*; do
  echo "Running $test"
  "$test" || failed=$((failed + 1))
done
echo "vm: $failed test binaries failed"
sync
reboot -f
INIT
chmod +x "$root/init"
(cd "$root" && find . | cpio -o -H newc --quiet | gzip -1) > "$work/initrd"

common=(-m 4G -smp 2 -nodefaults -display none -serial stdio -no-reboot
  -kernel "$kernel" -initrd "$work/initrd")
quiet="panic=-1 loglevel=4 random.trust_cpu=on"
case "$(uname -m)" in
  x86_64)
    accel=(-accel tcg -cpu max)
    if [ -w /dev/kvm ]; then
      accel=(-accel kvm -cpu host)
    fi
    machine=(qemu-system-x86_64 "${accel[@]}" "${common[@]}"
      -append "console=ttyS0 reboot=t $quiet")
    ;;
  aarch64)
    machine=(qemu-system-aarch64 -M virt -accel "tcg,thread=multi"
      -cpu "max,pauth-impdef=on" "${common[@]}"
      -append "console=ttyAMA0 $quiet")
    ;;
esac

log="$work/log"
timeout --foreground 900 "${machine[@]}" < /dev/null | tr -d '\r' | tee "$log"
if ! grep -qx 'vm: 0 test binaries failed' "$log"; then
  echo "::error::a test failed in the machine, or the machine stopped early"
  exit 1
fi
bash "$(dirname "$0")/require_tests.sh" "$log"
