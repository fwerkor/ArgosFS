#!/usr/bin/env bash
set -euo pipefail

prefer_stable_ubuntu_mirrors() {
	local source
	if [[ -f /etc/apt/apt-mirrors.txt ]] && grep -q 'azure\.archive\.ubuntu\.com' /etc/apt/apt-mirrors.txt; then
		printf '%s\n' 'https://archive.ubuntu.com/ubuntu/' | sudo tee /etc/apt/apt-mirrors.txt >/dev/null
	fi
	for source in /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources; do
		[[ -f "$source" ]] || continue
		sudo sed -i \
			-e 's|http://azure.archive.ubuntu.com/ubuntu|https://archive.ubuntu.com/ubuntu|g' \
			-e 's|http://archive.ubuntu.com/ubuntu|https://archive.ubuntu.com/ubuntu|g' \
			-e 's|http://ports.ubuntu.com/ubuntu-ports|https://ports.ubuntu.com/ubuntu-ports|g' \
			"$source"
	done
}

# GitHub-hosted Ubuntu images ship Microsoft's optional package feed.
# ArgosFS does not use it, and its intermittent HTTP 403 otherwise makes
# apt-get update fail even when the required Ubuntu repositories are healthy.
# Keep changes scoped to disposable GitHub Actions runners.
disable_unused_microsoft_feed() {
	[[ ${GITHUB_ACTIONS:-} == true ]] || return 0
	local source
	for source in /etc/apt/sources.list.d/microsoft-prod.list /etc/apt/sources.list.d/microsoft-prod.sources; do
		[[ -f "$source" ]] || continue
		# These dedicated runner-image files contain only the optional feed.
		sudo mv -- "$source" "$source.disabled"
	done
}

apt_get() {
	local attempt
	local max_attempts=${APT_MAX_ATTEMPTS:-4}
	for ((attempt = 1; attempt <= max_attempts; attempt++)); do
		if sudo apt-get \
			-o Acquire::ForceIPv4=true \
			-o Acquire::Retries=3 \
			-o Acquire::http::Timeout=15 \
			-o Acquire::https::Timeout=15 \
			-o DPkg::Lock::Timeout=120 \
			"$@"; then
			return 0
		fi
		if ((attempt == max_attempts)); then
			return 1
		fi
		echo "warning: apt-get failed (attempt $attempt/$max_attempts); retrying" >&2
		sleep $((attempt * 10))
	done
}

use_azure_ubuntu_mirror() {
	local source
	if [[ -f /etc/apt/apt-mirrors.txt ]]; then
		printf '%s\n' 'https://azure.archive.ubuntu.com/ubuntu/' | sudo tee /etc/apt/apt-mirrors.txt >/dev/null
	fi
	for source in /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources; do
		[[ -f "$source" ]] || continue
		sudo sed -i 's|https://archive.ubuntu.com/ubuntu|https://azure.archive.ubuntu.com/ubuntu|g' "$source"
	done
}

# Download before invoking dpkg, so a mirror outage cannot interrupt package
# configuration. Apply the same fallback to all required dependency sets.
install_required_packages() {
	local -a packages=("$@")
	if [[ ${GITHUB_ACTIONS:-} == true && $(dpkg --print-architecture) == amd64 ]]; then
		# Fail over promptly instead of spending every retry on the same mirror.
		if ! (APT_MAX_ATTEMPTS=1 apt_get -o APT::Update::Error-Mode=any update &&
			APT_MAX_ATTEMPTS=1 apt_get -o Acquire::Retries=1 install -y --download-only --no-install-recommends "${packages[@]}"); then
			echo 'warning: primary Ubuntu archive unavailable; retrying via Azure mirror' >&2
			use_azure_ubuntu_mirror
			apt_get -o APT::Update::Error-Mode=any update
			apt_get -o Acquire::Retries=1 install -y --download-only --no-install-recommends "${packages[@]}"
		fi
	else
		apt_get -o APT::Update::Error-Mode=any update
		apt_get install -y --download-only --no-install-recommends "${packages[@]}"
	fi
	apt_get install -y --no-download --no-install-recommends "${packages[@]}"
}

case "${1:-}" in
	""|--benchmark|--sve|--musl) ;;
	*) echo "usage: $0 [--benchmark|--sve|--musl]" >&2; exit 2 ;;
esac

disable_unused_microsoft_feed
prefer_stable_ubuntu_mirrors
case "${1:-}" in
	--benchmark)
		install_required_packages \
			build-essential e2fsprogs xfsprogs btrfs-progs f2fs-tools \
			zfsutils-linux mdadm fuse3 libssl-dev pkg-config
		# bcachefs is not packaged for every runner image/kernel combination.
		if ! command -v bcachefs >/dev/null; then
			apt_get install -y --no-install-recommends bcachefs-tools ||
				echo "::warning::bcachefs-tools unavailable; benchmark will record a skip"
		fi
		exit 0
		;;
	--musl)
		install_required_packages musl-tools
		exit 0
		;;
	--sve)
		install_required_packages qemu-user
		exit 0
		;;
esac

install_required_packages \
	acl \
	attr \
	autoconf \
	automake \
	bison \
	build-essential \
	clang \
	dmsetup \
	file \
	flex \
	fuse3 \
	g++ \
	gawk \
	gettext \
	git \
	libncurses-dev \
	libssl-dev \
	pkg-config \
	python3 \
	rsync \
	smartmontools \
	socat \
	unzip \
	wget \
	zlib1g-dev

optional_packages=(
	gcc-multilib
	qemu-utils
)
case "${ARGOSFS_CI_QEMU_ARCH:-all}" in
	x86_64)
		optional_packages+=(qemu-system-x86)
		;;
	aarch64|arm64)
		optional_packages+=(qemu-efi-aarch64 qemu-system-arm)
		;;
	riscv64)
		optional_packages+=(qemu-system-misc)
		;;
	all)
		optional_packages+=(qemu-efi-aarch64 qemu-system-arm qemu-system-misc qemu-system-x86)
		;;
	*)
		echo "unknown ARGOSFS_CI_QEMU_ARCH=${ARGOSFS_CI_QEMU_ARCH}" >&2
		exit 2
		;;
esac
for package in "${optional_packages[@]}"; do
	if apt_get install -y --no-install-recommends "$package"; then
		continue
	fi
	echo "warning: optional CI package was unavailable on this runner: $package" >&2
done
