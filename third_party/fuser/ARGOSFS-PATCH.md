# fuser 0.18.0 downstream patch

Source: crates.io fuser 0.18.0 (MIT, LICENSE.md). The library advertises Linux
FUSE 7.40 but omits the SYNCFS operation introduced in protocol 7.36. A writable
filesystem with deferred metadata must honor this kernel durability barrier.
This copy adds opcode 50, the input ABI, parsing/dispatch and an optional
Filesystem::syncfs callback, plus the FUSE_HAS_SYNCFS INIT flag (bit 44).
ArgosFS enables automatic deferred submission only when the kernel advertises
that flag; explicit -o async on older kernels accepts the syncfs limitation. The only other changes are dead-code
annotations on unused upstream ABI structures visible in a path dependency.
Replace this dependency when upstream supports SYNCFS.
