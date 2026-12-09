# Linux Kani C compiler qualification

The Sail 0.4.2 candidate at `5cfe64835` fixes issue 879 on a newly provisioned
Ubuntu 24.04 x86-64 EC2 c7i.4xlarge in us-east-1. The release-stage binary
uses the pinned Kani fork, CBMC 6.11.0 and the original nightly Rust payload.
The same installed stage served the host and a user namespace mapping only the
runner's UID. In that namespace, the owner of `/usr/bin` appears as UID 65534.

| Run | Dependency-free harness | Harness with a local build-script dependency |
|---|---|---|
| Attested 0.4.1 archive, ordinary host | Bounded success | Bounded success |
| Same archive, user namespace | SAIL6304, goto-cc could not execute gcc | SAIL6304, rustc could not find cc |
| Stock Kani, ordinary host | Valid assertion passed, edited assertion failed | Valid assertion passed, edited assertion failed |
| 0.4.2 stage, ordinary host | Fresh success, local receipt hit, edited assertion refuted | Fresh success, unchanged run live, edited assertion refuted |
| Same stage, user namespace | Fresh success, local receipt hit, edited assertion refuted | Fresh success, unchanged run live, edited assertion refuted |

The fixed tests used locked, offline Cargo projects and installed the
supplementary compiler in the affected namespace. The EC2 captures, original
failures and direct-driver logs have archive SHA-256
`9a048c1a2fbfabfcb1c5094d236b55d15c425fe0196dedb520044b4ac2fdd2cd`.

Independent Fedora controls at the same commit checked the complete 18,107-file
compiler inventory and reproduced the two statically linked native launchers.
Both fresh and warm fallback execution passed with an unavailable host shell
and unusable ambient cc and gcc commands. Changing one fallback file refused
a warm lookup with SAIL6303. Restoring it restored the hit. Concurrent runs on
the two routes kept separate targets, manifests and receipts. Independent
evidence archive SHA-256
`eef1097ad9b722c75987ea12ee7a08938362e70ba867bd7bca5450de901cc610`.

Earlier attempts:

- 2026-12-09, before `5cfe64835`. The initial shell launcher allowed a warm
  hit while fresh preprocessing failed with the host shell unavailable.
  Replaced it with the digest-checked native launcher.
- 2026-12-09, `5cfe64835`. The clean-node regression runner initially failed
  during lockfile preparation because the staged Cargo searched the host for
  rustc. Selecting its staged rustc explicitly produced the results above.
