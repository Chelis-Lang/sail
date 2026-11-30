# Kani MCP native edit loop and health

Status: the W9 gate in the [Kani phase design](../design/kani-phase.md) is
unmet. It requires near-bound health and an agent-loop bench row. Health
reports cost, peak memory and near-timeout, but `unwind_headroom` is always
null, and the edit loop below is a validation record, not a `bench/` row.

The bounded Kani MCP tools exercised a real pinned Kani runtime on a native
Linux `c7i.4xlarge` in `us-east-2`. The exact composed source for this run
was `5f18bb947fa5020b64555ba4bdafbc489cce7943`. The benchmark recorded the
EC2 identity, binary digests, all stdio tool replies and refusal evidence.

All 18 steps passed across three fresh project copies. Each round checked
cold verification, unchanged receipt replay, a source edit producing a
counterexample, a revert to the original receipt, mixed assertion and
unwind observations, and an unknown-harness refusal. Live comparisons ran
with both reuse tiers disabled. Mixed failures retained their bounded and
no-claim classifications. `kani_health` kept the original timing and limit
sources associated with its session capture.

| Client operation | Median wall time |
|---|---:|
| Cold verification | 464 ms |
| Unchanged receipt | 82 ms |
| Edited source | 384 ms |
| Reverted receipt | 83 ms |
| Assertion and unwind controls | 424 ms |
| Missing-harness refusal | 243 ms |

The same native composition returned 234 Same in the fast corpus and
passed all seven fault controls. A separate real signed-source exercise
checked the complete CLI receipt, signer, solver, original costs and
bounded authority through both MCP tools. It used a verified receipt for
the exact project and current composition on the same host. The
[separate W8 record](kani-signed-ci.md) contains the cross-machine gate.

Independent review verified the observed zero deadline and native timeout
source when supervision still refused the attempted observation. The
supervision crash, exit 2 and null claim and tier remained visible. Review
of the fixed MCP source `d1de7971` passed, with report SHA-256
`e527fdb0f3d5db5e7cac09f01b17aabac5f28e48cfc2fbadfb2c903dafddb1a1`.

The native archive SHA-256 is
`bc8adf9cfc06416e8d35e40ceb6e7443f772b2590f08952b2dfcf760068516f9`.
It includes the edit loop and signed projection, and a failing first run
of the pre-push MCP contract example. Its fixed tool-list contract and
expanded assertions passed the focused example and transport tests.
The exact final gate source `f00ecf5e84775c997211c67c0341e862e3c2abf6`
passed the native Linux workspace gate (1,668 tests), pinned solver tests,
every end-to-end phase and Verus fast PR conformance. On the same native
composition, both MCP tools projected the confirmed remembered-best
MiniSat selection for four live cases, one from lading-throttle and
three from x86_64. Each case retained the exact ordinary-solver check
inventory and projected the observed solver and bounded result. The full
S7 corpus also passed its [separate native gate](kani-solver-selection.md).

The pre-push and remembered-best projection archive is
`2026-11-29-kani-d3-f00ecf5e-final.tar.gz`, SHA-256
`2963db4f23c66797d50be008dd8038639590ac1503280d90f78a691843a06206`.

The standalone MCP health branch at `de00785c` also passed the full
native Linux pre-push on `c7i.8xlarge` in `us-east-2c`. It passed
1,668 workspace tests, all 55 pinned-solver tests, every end-to-end
phase and fast Verus PR conformance. Archive SHA-256
`74f936866593e5e5117bc89d27d3381be93864ef03b41eafd9d0d38c9d3f31a9`.

## Earlier attempts

- `02b6ca1e`, 2026-11-29, preliminary native edit loop passed. The workspace
  check retained the older 18-tool list and refused the two new tools.
  Archive SHA-256 `337f254a3edac081a315b2a5bef951722b32363b63f637afb006466a12d51010`.
- `5f18bb94`, 2026-11-29, exact tool transport and all 1,666 workspace tests
  passed. The independent installed-contract example still required the
  old tool list. The archive above preserves that gate failure.
