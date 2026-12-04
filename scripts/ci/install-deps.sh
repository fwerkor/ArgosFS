#!/usr/bin/env bash
set -euo pipefail

apt_install="$(dirname "${BASH_SOURCE[0]}")/apt-install.sh"

case "${1:-}" in
	""|--benchmark|--sve|--musl) ;;
	*) echo "usage: $0 [--benchmark|--sve|--musl]" >&2; exit 2 ;;
esac

case "${1:-}" in
	--benchmark)
		"$apt_install" \
			build-essential e2fsprogs xfsprogs btrfs-progs f2fs-tools \
			zfsutils-linux mdadm fuse3 libssl-dev pkg-config
		exit 0
		;;
	--musl)
		"$apt_install" musl-tools
		exit 0
		;;
	--sve)
		"$apt_install" qemu-user
		exit 0
		;;
esac

required_packages=(
	acl
	attr
	autoconf
	automake
	bison
	build-essential
	clang
	dmsetup
	file
	flex
	fuse3
	g++
	gawk
	gettext
	git
	libncurses-dev
	libssl-dev
	pkg-config
	python3
	rsync
	smartmontools
	socat
	unzip
	wget
	zlib1g-dev
)

optional_packages=(gcc-multilib)
qemu_packages=(qemu-utils)
case "${ARGOSFS_CI_QEMU_ARCH:-all}" in
	x86_64)
		qemu_packages+=(qemu-system-x86)
		;;
	aarch64|arm64)
		qemu_packages+=(qemu-efi-aarch64 qemu-system-arm)
		;;
	riscv64)
		qemu_packages+=(qemu-system-misc)
		;;
	all)
		qemu_packages+=(qemu-efi-aarch64 qemu-system-arm qemu-system-misc qemu-system-x86)
		;;
	*)
		echo "unknown ARGOSFS_CI_QEMU_ARCH=${ARGOSFS_CI_QEMU_ARCH}" >&2
		exit 2
		;;
esac
if [[ ${ARGOSFS_CI_QEMU_ARCH:-all} == all ]]; then
	optional_packages+=("${qemu_packages[@]}")
else
	required_packages+=("${qemu_packages[@]}")
fi
"$apt_install" "${required_packages[@]}"
for package in "${optional_packages[@]}"; do
	if "$apt_install" --optional "$package"; then
		continue
	fi
	echo "warning: optional CI package was unavailable on this runner: $package" >&2
done
