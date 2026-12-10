# Shipped vstd and dependency retention on failed builds

Issue [881](https://github.com/jeffreykentjr/sail/issues/881) was compared
on the attested 0.4.1 Linux archive and a native 0.4.2 stage at `1d431c0a`.
The Ubuntu 24.04 c7i.4xlarge in us-east-1 used the original four-component
Rust 1.99.1 install, a fresh project and cache, and a separate copy of the
release engine in the normal cache location.

| Run | 0.4.1 | 0.4.2 stage |
|---|---|---|
| Fresh target, no flags | Generic SAIL3138 and empty trace | Release proof |
| No-op feature, recorded rlimit 100, or roots-only rlimit | Generic SAIL3138 on each new target | Release proof for each |
| Two false library postconditions in a package with a binary | Both exit 101, vstd rebuilt on the second failure | Both exit 101, vstd retained across both |
| Restore the correct library | Exit 0, vstd rebuilt | Exit 0, vstd retained |

The new stage selected the archive twin automatically. Explicitly selecting
the cache copy still selected it. The independently reviewed Fedora 43
control also retained the failure diagnostics byte for byte against stock.
Fedora's two native proc-macro libraries differed from the release, so its
cold call verified vstd. The review independently recomputed the observed
key, all three recorded keys and the differences that the trace names.
Adding an extra source file to the admitted Vest profile produced its exact
package and filename in both the note and the parent trace.

The original larger project was unavailable. Selecting a binary in the same
package as its failed library reproduced the reported four-package SAIL3146.
Selecting just the library retained vstd. A failed library with another
selected package whose binary never started retained the conservative rebuild.

| Evidence | SHA-256 |
|---|---|
| 0.4.1 and first fix on native EC2 | `599269e8f0a982914669fcf56bfe72363b5b44a6f4a50f96d6d8e3dc06b8d284` |
| Reviewed stage on native EC2 | `291534b7b1fb88290872f9103011df9dd1bdaedc553b5f22bc15a0fed4a1379b` |
| Independent 0.4.1 Fedora and Ubuntu comparisons | `019e50eaf321027f16e8d6b0639ddee90c0dcf7c5e115a2ad2d57b3923674aaa` |
| Independent final audit | `f573886c8b1a4955fd46f9e63441c4a95e13c9bad5baf17582bb9c21fe46fd2b` |

Earlier attempt, 2026-12-09, `ac00b480`: a real Vest extra-file control
received the default profile's lockfile advice. The corrected stage identifies
the extra file in the admitted profile.

Run `python3 scripts/test-release-verus-reuse.py RELEASE_ROOT` against a
native unpacked archive on the corresponding release platform.
