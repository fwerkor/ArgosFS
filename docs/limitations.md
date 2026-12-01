# Limitations

ArgosFS rootfs support is currently implemented as a FUSE filesystem, not a
Linux kernel filesystem. The initramfs must include the daemon and kernel FUSE support. The daemon must be started before
`switch_root` and kept alive after handoff.

The loop/raw backend now uses real block offsets and raw metadata regions, but
the first production hardening pass is still needed before using it for
irreplaceable data. In particular:

- QEMU boot and destructive raw-device tests require a privileged environment.
- Performance is not expected to match mature kernel filesystems.
- Obsolete metadata formats are not supported; incompatible pools require a
  backup and fresh format.
- Large-scale topology changes, slow physical devices and sustained workloads
  require separate qualification; see [testing](testing.md).
- Degraded readonly rootfs is covered for missing loop images. Degraded rw must
  be explicitly selected and still requires enough online placement capacity for
  new writes.
- The CapOS image rule emits a loop-backed ArgosFS root pool artifact for the
  image builder; target-specific boot media still needs to pass the resulting
  member images or raw devices through the kernel command line.

Host-directory volumes use sparse members of the same certified engine. It is not the
recommended CapOS rootfs backend.
