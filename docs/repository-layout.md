# Repository Layout

ArgosFS keeps implementation, integration assets, validation harnesses, and research artifacts in separate top-level areas:

- `src/` contains the Rust library and CLI implementation.
  - `src/volume_api.rs` exposes the shared certified volume handle.
  - `src/storage/raw/managed_pool.rs` owns member discovery, leases, topology, and pool-level administration.
  - `src/storage/raw/paged_metadata/` implements the authenticated tree, namespace, object ownership, allocation, and maintenance.
  - `src/cli/` separates clap command definitions from tree import/export helpers and command dispatch.
- `tests/` contains Rust integration tests. `tests/managed_pool.rs` and `tests/volume.rs` exercise the certified engine; `tests/integration.rs` covers independent utilities and CLI flows.
- `scripts/ci/` contains reusable CI setup and logging helpers.
- `scripts/tests/host/` contains host-side validation scripts that can run without a prepared QEMU image.
- `scripts/qemu/` contains CapOS image build helpers and QEMU boot/runtime test harnesses.
- `scripts/compat/` contains mounted-FUSE and optional POSIX compatibility checks.
- `scripts/experiments/` contains artifact-evaluation experiment drivers.
- `scripts/validation/` contains retained end-to-end validation workflows.
- `atest/` is the workspace-excluded `argosfs-atest` package (binary `atest`): a randomized
  concurrency, crash, bit-rot, torn-write, and flush-loss stress harness with a
  host-side durability oracle and a deterministic parity-reconstruction drill.
- `integrations/` contains initramfs and systemd templates for generic Linux and CapOS.
- `website/` contains the static project website.

The intent is to keep large files bounded by subsystem and make future changes land near the code or harness they affect.
