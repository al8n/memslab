#!/usr/bin/env bash
# Builds a small Linux kernel for `ci/vm_run.sh`, natively.
#
# Usage: ci/vm_kernel.sh <version> <page size in KiB> <output>
#
# <version> is a release, such as 6.1.196. The configuration starts from
# nothing and adds what a machine without disk or network needs to run test
# binaries: a serial console, a root file system in memory, sockets and
# io_uring. A page size other than 4 KiB exists on arm64 alone.
set -euo pipefail

if [ "$#" -ne 3 ]; then
  echo "usage: $0 <version> <page size in KiB> <output>" >&2
  exit 2
fi
version="$1"
pages="$2"
output="$(realpath -m "$3")"

tree="$(mktemp -d)"
trap 'rm -rf "$tree"' EXIT
curl -fsSL --retry 5 --retry-all-errors \
  "https://cdn.kernel.org/pub/linux/kernel/v${version%%.*}.x/linux-$version.tar.xz" |
  tar -xJ -C "$tree" --strip-components=1
cd "$tree"

{
  # The machine, and a way in and out of it.
  echo SMP PRINTK BUG KALLSYMS TTY MULTIUSER HIGH_RES_TIMERS BLK_DEV_INITRD \
    RD_GZIP BINFMT_ELF BINFMT_SCRIPT
  # Files and system calls that the test binaries use.
  echo PROC_FS PROC_SYSCTL PROC_PAGE_MONITOR SYSFS DEVTMPFS SHMEM TMPFS \
    FUTEX EPOLL EVENTFD SIGNALFD TIMERFD POSIX_TIMERS ADVISE_SYSCALLS \
    MEMBARRIER FILE_LOCKING NET UNIX INET IO_URING
  case "$(uname -m)" in
    x86_64)
      echo 64BIT PCI ACPI HYPERVISOR_GUEST PARAVIRT KVM_GUEST SERIAL_8250 \
        SERIAL_8250_CONSOLE
      ;;
    aarch64)
      echo SERIAL_AMBA_PL011 SERIAL_AMBA_PL011_CONSOLE "ARM64_${pages}K_PAGES"
      ;;
  esac
} | tr ' ' '\n' | sed 's/.*/CONFIG_&=y/' > wanted.config

make -s tinyconfig
./scripts/kconfig/merge_config.sh -m .config wanted.config > /dev/null
make -s olddefconfig
missing="$(grep -vxFf .config wanted.config || true)"
if [ -n "$missing" ]; then
  echo "::error::Linux $version has no such option, or it needs another one: $missing"
  exit 1
fi

make -s -j"$(nproc)"
mkdir -p "$(dirname "$output")"
cp "$(make -s image_name)" "$output"
ls -l "$output"
