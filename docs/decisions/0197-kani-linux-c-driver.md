# 0197. A pinned C compiler for Kani on Linux x86-64

Accepted for Sail 0.4.2.

Issue 879 reproduced on native EC2 when the runner's Linux user namespace
mapped its own UID and left host root unmapped. Both system directories had
overflow UID 65534. The existing ownership check correctly excluded them.
CBMC calls gcc to preprocess C, and rustc uses cc to link Cargo build scripts.

Keep the existing system-directory policy. When those directories cannot
supply both executables, install the official Zig 0.15.2 x86-64 Linux archive
beside the Kani runtime. Bind its byte length and SHA-256 before unpacking.
Build a relocatable static driver with the pinned compiler and a fresh cache,
then verify the driver digest. Both driver names invoke Zig with the archive's
C frontend, linker and x86-64 GNU libc 2.39 sysroot.

The stage manifest authenticates the complete supplementary file inventory
before execution or replay and rechecks it after execution. The kept target,
CBMC result store and receipt key distinguish the selected compiler. Cargo
metadata and the live driver use the same compiler route. The supervisor and
staged verifier tools retain precedence on the child search path.

This adds a roughly 54 MB download on affected installations. Run setup inside
the namespace that needs it. The fallback uses the existing host glibc floor.
The installer carries the launcher source in the published CLI crate.

The [native qualification record](../validation/kani-linux-c-driver.md) covers
both compiler routes, the failing controls and the original 0.4.1 captures.
