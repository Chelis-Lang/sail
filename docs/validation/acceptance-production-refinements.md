# Production acceptance refinement qualification

Status: selected production bodies and model refinements pass direct stock
checking on native macOS arm64 and Linux x86-64. Native pre-push correctness
gates, hosted checks and full fast/standard conformance pass. The owner accepts
the bounded native timing result below; broader release performance and the
service-wide safety theorem remain open.
The original results apply to checkpoint `fe8be9ee`; fresh qualification of
the combined revision-only input projection is recorded below.
This record owns the scope of the
[production refinements](../design/acceptance-production-refinements.md).

## Kani remembered-best dependency binding, 2026-11-29

[ADR 0192](../decisions/0192-kani-remembered-best.md) reuses Kani's manifest
option checker. The composed W7 and signed-receipt base already enables
the workspace TOML parser for that checker. The composed candidate
retains the complete base lock
`3955f560425127458bd975ee3683e0c8b45c1def688a137582e6455ebbae226d`
and its strict refinement binding. The standalone D2 branch required a
separate lock binding because that branch introduced the Kani TOML edge.

## Dependency-lock source review, 2026-11-11

The #714 candidate updates `rustix` from 1.1.5 to 1.1.6 in the main and
temporal workspaces for RUSTSEC-2026-0486. Independent source review confirms
that each lock changes only that package's version and archive checksum;
every package count, dependency edge and selected feature is unchanged.
The parser production graph and its source-shared bodies are unchanged, and
neither its production nor development dependency closure contains `rustix`.
Only the reviewed root-lock binding in `PARSER_NATIVE_SHA256` advances, from
`14fb80934b5a6cdf3165d9c3b090efadbeb1ee1a8319df688e4fead45a2b0845` to
`0ce8fdba02d1a8b234fe173366585afecc465ad829f44fac0a13de6cdf8b0905`.
No proof claim, control, source inventory or comparison is relaxed.

The upstream fix separates extended-attribute size queries from initialized
buffer results. Sail calls none of those APIs. Its used file-open, polling,
identity and process-control wrappers were reviewed; the patch's additional
filesystem changes have completed the native runtime qualification recorded below. The separately
pinned Verus source lock and existing runtime archives are unchanged.
The [native gate record](native-job-lifecycle.md) identifies executed checks
including the complete conformance, model and production-refinement results.
Source review alone is not a passed acceptance gate.

## Campaign module assembly review, 2026-11-11

The campaign API adds only `pub mod campaign` to the existing API crate root.
Independent source review approves advancing only `API_LIB_SHA256` from
`4d3bb159da951aa9f9b556f0896a2170e59dfc6799f57a4dded9e9ab3855f935`
to `ba68119ed3101973f4dd531d52456cb86e1d150d6095608743b92f1320eef18e`.
Protected factory bodies, visibility, assembly targets and dependency edges are
unchanged. The new module has no path override, exported macro, unsafe override
or protected-factory reexport. It receives no Stock-compiled proof claim.

An owned native Python experiment first confirms the old binding refuses this
new assembly, then changes only the candidate constant in that process: all
53 source-capture tests and six additional module/path/unsafe/reexport/patch
negative controls pass. Seven roots and all 338 captured paths retain their
inventory/source guards. This is a bounded source/binding decision, not a
passed local gate or acceptance of the campaign classifier. Full implementation
and affected checker execution remain pending.
## Conformance capture dependency binding, 2026-11-11

ADR 0113 adds the existing `sha2` dependency to `sail-conformance`. Independent
review parses both locks: each contains 255 packages, and the sole textual
and semantic change is that one dependency edge. Every package version,
checksum and other edge is unchanged. The parser production/development
closure (25 packages including `proptest`), acceptance closure, source bodies,
workspace manifest and layering table are unchanged. Only the exact root-lock
binding advances from `0ce8fdba02d1a8b234fe173366585afecc465ad829f44fac0a13de6cdf8b0905`
to `8cf710f08156bac9f28e959decafb0c7074543d089c6ab8d2dc0e3adbacc6fbe`.
This source-review approval permits binding maintenance; it adds no Stock
proof claim and does not qualify the capture implementation. Actual checker
execution remains pending in the [capture record](conformance-compiler-capture.md).

## Recorded-health API assembly, 2026-11-12

Fresh review separately approves only API root SHA-256
`59f7668d93becc3c7cdf8677832307ce65b5714b562b0a52546f3798cded8e07`
and its health-only output declaration inventory update. The sole root change
exports `health`; FunctionReport adds the optional health metadata member.
The complete selected output/project proof stencils stay byte-identical
(`a7e4a6475ac12f1e598778714017a70dd7f6d8ca7c802c1fcb0f1174b8f045ef`,
`1b368edc81a33567cbb3fcb9bdd6747d8fa15ee338ed80c24f1ea4fae20b733f`).
Checked authority/sorting/request-mode sources and all four forwarding
bodies are unchanged. The in-memory candidate passes 78 checker controls;
four changed actual forwarders refuse. The implementation's separate review
rejection remains visible in [proof health](proof-health.md). This bounded
assembly approval is not a health theorem or implementation qualification;
current native gates and actual affected acceptance runners remain pending.

## Unsourced-receipt native-binding review (#683, #704)

The unsourced-check gate changes only `receipt_success` in `adapter.rs`: a
report with a check whose answer the cache never recorded publishes no
reusable receipt. The three bound callers `report_verification_arguments`,
`cargo_driver_options_with` and `effective_verus_arguments` are
byte-identical to main; the first remains the delegate to the unchanged
`request_mode.rs` import. The reviewed adapter SHA-256 is
`1534b71a2af923a661194d155224601cf3d24d9b1591342f18c5c62e56e88337`,
superseding the #607 pin below. As there, the caller and delegation review,
not the hash, justifies the native-source pin update.

## Metadata memo native-binding review (#607)

The recovered metadata memo changes only `cargo()` in `adapter.rs`.
The three bound callers `effective_verus_arguments`, `cargo_driver_options_with`
and `report_verification_arguments` are byte-identical to main; the last remains
the delegate to the unchanged `request_mode.rs` import. Dispatch clears private
metadata settings before real Cargo and may serve only its metadata branch.
The reviewed adapter SHA-256 is
`b2381428fc4c3100139b92d3ad59f60d7ddd3390c7aa074c108f4ef8d15a215f`.
Hashing alone proves no behavior; the caller and delegation review justifies
the native-source pin update. The disabled native store remains disabled.

On 2026-10-29, native EC2 c7i.8xlarge/us-east-1, committed `3de561fc` passes
the direct Stock matrix: all six positive roots and 272 ordinary failing
controls (278 total). Positive verified counts are query295, inputs59,
authority188, parser135, command108 and persistence65, each with zero errors.
A complete source capture at `82fee522`, rebased onto the independently
qualified raw-prefix main, produces byte-identical drivers and dependencies
for all 278 programs. That correspondence check makes zero Stock calls; the
additional prefix controls retain main's separate qualification.

At `82fee522`, the full native image gate passes 1,244 ordinary tests and
solver51. Full E2E including extra, all four full-fast arms (147 Same / 3,451
functions each), all four standard arms (159 Same / 13,166 functions each)
and all 21 mutation/control rows pass. No unstable/different/infrastructure
outcomes or skipped projects occur. Resource-only drift remains reported
separately. Memo-disabled output equality and a nonempty disabled-store control
are active in E2E. Combined Mac source `0d3138d1` passes strict Clippy and
1,238 non-solver tests with the same metadata implementation. The rebased `0326d4b5` passes the full native image gate again (1,244 tests).

A warm `sail new --lib` demo on that same isolated c7i.8xlarge compares
`SAIL_MANAGED_METADATA_MEMO=0` and `1`, both with `SAIL_MANAGED_NOOP=0`.
Twenty interleaved pairs follow retained cold/warm setup; all 40 measured
JSON calls are Current and start zero verifiers. Median external wall time
is 0.214241 s disabled and 0.184444 s enabled (29.797 ms lower). This isolates
the memo; it does not separately attribute the unconditional unused-receipt
cuts or establish the four-project release bar.

The current-main join `ae309d6d` (including #614's unchanged cache-path fix)
passes a fresh complete native gate (1,247 tests), solver51, full E2E including
extra and PR conformance (33 Same / 311 functions in all four arms).

Seven rotated tiny-project rounds compare stock, `b41a4504` and staged
`0326d4b5` on the same native Linux host, independent warmed projects/caches,
with replay disabled. All 63 measured calls succeed; retained cold setup is
excluded from these medians. This exercises a one-function body edit, an
unchanged call and return to the original body.

| Median seconds | Stock | Before | After |
|---|---:|---:|---:|
| Edit | 0.773929 | 0.961946 | 0.929423 |
| Unchanged | 0.111195 | 0.213797 | 0.185208 |
| Revert | 0.775176 | 0.958623 | 0.925926 |

These modest improvements do not meet the tiny-project stock-parity goal.

Raw evidence remains outside Git:

| Artifact | SHA-256 |
|---|---|
| Direct Stock matrix | `16a0652a8e9e54ad02cfa1c733544fa9c2983a838510e5b18468cfb6dc0f3042` |
| Complete program correspondence | `0a1eaf0506e0b461f70b33b005c86f4570b4ef13f7d6c4dafec83abb39ce7df1` |
| Current-main joined gate | `a03577b6052ffc5d38d67e675cedf29df854d260b91e13f980d501e2c4891617` |
| Seven tiny-project rounds | `210a89bb1c9ee30813e1e400120cc7c16c1129c78e439ec558d1f25e1dc70b1c` |
| Rebased native gate and staged build | `2fed11ea8be0105f51742d2e64726812a5021dd6509afdac2b93d8831eff860c` |
| Twenty paired memo controls | `ee95d276f71dabda1933ac1a478bb8811ab0df3a032844b87242a63a1830bae8` |
| Current native gate and conformance | `ae5e7e99627f4284d5ab46e21573611425281726489d418599f5cf03a3e3050f` |

Indexed hosted failure, `de8961b8`: Solver tests passes 50/51; the unchanged
`replayed_statistics_may_differ_in_resource_count` control prints genuine Z3
statistics rather than its deliberately rewritten cache entry (#616). Exit0
and stderr agree. One complete failed-job workflow rerun passes the unchanged solver51 control;
this does not establish the cause. The assertion is unchanged. Raw job
log SHA-256 `39e56589ad2e2162683edf734400d75284d21dd0a6cda9b7793b4e0287fd7e1b`.

Indexed attempt: the first native timing wrapper lacked its temporary parent
and stopped before measurement. Creating that directory yields the complete
40-sample comparison above; correctness and staging had already passed.

## Consolidated acceptance-audit bugfix candidate

The separate source-envelope optimization (#534) at `a891b3a0` passes the
complete native 48-test source suite and fresh 25-case direct Stock refinement
matrix: query 134 checks/263 functions, inputs 54/91 and authority 174/303.
All 22 negative controls fail ordinary verification under the unchanged
120-second deadline, one thread and normal resource limits. The complete
25 captured programs are byte-identical to parent `b61603bc`. No new model
mathematics, production Rust, proof source, manifest or runtime is introduced.
The retained source tests cover all 45 baseline controls plus exact source/proof
mode separation, spoofed string-subclass refusal and mutable truth values.

On the dedicated native EC2 `c7i.4xlarge` in `us-east-1`, four cold paired runs
compare the identical complete 25-program capture/validation workload. Each
sample runs in a fresh process with explicitly empty syntax caches; pair order
alternates. Git capture, assembly/import checks, full initial/final inventories,
all complete generated programs and both filesystem drift checks remain active.

| Pair | Order | Parent seconds | Cached seconds |
|---|---|---:|---:|
| 1 | Parent, cached | 5.919557 | 5.012783 |
| 2 | Cached, parent | 6.067294 | 4.920863 |
| 3 | Parent, cached | 6.035451 | 4.932509 |
| 4 | Cached, parent | 5.932582 | 4.944062 |

All samples are retained. Median paired cached/parent ratio is 0.825315,
about 17.47% lower time for this proof-tooling workload. Each cached sample
records 135 hits and 34 misses in the bounded 128-entry successful-syntax cache.
This is not a product verification-speed or full source-suite timing claim.
The full refinement matrix takes 236.775 seconds; the complete qualifier,
including source tests, all paired runs and final validation, takes 306.734
seconds. Core image SHA256 is
`338fdef13e0182ca8433ab65db9f17eabc6500639c36ec527417fdcfb3e33fa1`.
Final Git source, image and every pinned Stock runtime file are rechecked.

Raw native evidence is preserved by byte-identical authenticated PUT/GET:
`experiments/2026-10-27/acceptance-envelope-a891b3a0-paired-native.tgz`,
6,402,364 bytes, SHA256
`307efa10456a8b70c0b02f00148086bff08f4a1535bf38505bb0d374d7932468`.
This source-only optimization changes no corpus entry, query generation or
runtime selection. Historical larger-branch timings are not reused for this cut.

After the cache-core merge `06f0eceb`, the complete source-only comparison at
`d4499697` reconstructs all 157 current production programs, including every
registered control. Drivers and every compiled file are byte-identical with
and without this optimization; both complete inventories and source guards
pass. The underlying validator's parsed function is identical to the parent's
after accounting for its private name. All 56 current source tests pass,
retaining the parent's 53 controls and the three cache-specific tests.
This comparison makes zero Stock calls. The unchanged compiled programs retain
the parent's independently audited [cache-core proof qualification](cache-ownership-core.md);
the original 25-program native timing above remains scoped to that workload.
No new 157-program timing or whole-head native execution is claimed.

The main-based bugfix extraction changes qualification tooling and fixture
isolation independently of the broader #378 production refinements. Its
current implemented scope is:

| Finding | Correction | Evidence and limits |
|---|---|---|
| #454, #508, #537 | Preserve function contracts, loop annotations, erased proof groups and all but one proof-delimited runtime interval; refuse proof-only faults and bare verification statements | All 45 local source tests pass. All 22 existing control objects and 25 captured programs remain unchanged; comparison makes zero Stock calls |
| #532 | Accept digits in reviewed proof-import identifiers | Exact import hashes, allowed prefixes and cfg/body refusals remain; covered by source tests |
| #419 | Resolve configuration homes from the same supplied environment | Supplied-home and CARGO_HOME-precedence regression passes in the native gate at `9597caad` |
| #514 | Distinguish the exact `.union(` member expression from an erased declaration | Positive Set union and all erased-declaration/alternate-macro refusals pass |
| #432 | Match lexer regexes at absolute source positions, avoiding remaining-tail copies | Six lexical span/literal/refusal regressions pass; no token/envelope memoization or new main timing claim |
| #475 | Separate core/Singular target volumes by physical checkout | Actual-wrapper fixture passes on macOS with a recording Docker substitute; separate checkouts differ, same checkout/alias stay warm. Native aggregate uses a fresh physical-checkout target volume |
| #540 | Restore generated-file scenario source and build script before later stock-oracle controls | Full local native E2E passes at `9597caad`, retaining every comparison/assertion |

Native aggregate `9597caad4e2311b642b7470764376928cbbd426c` passes:
1,161 Rust tests, solver51, model29, refinement25, full local E2E (all phases
and extras), and PR conformance. All 25 captured programs equal main byte for
byte. Host: c7i.4xlarge, x86-64 Linux, us-east-1; core image
`sha256:85ce0f274de085e47ae6bd297555fa4c43b58e18c6c3c4b392e0c608219899f2`.
Artifact `acceptance-audit-bugs-9597caad-native.tgz`, 7,023,701 bytes, SHA-256
`f77e197e5922752d69e61a00d3c50a1dc89430c41592e8ecfb856a180a333f10`;
source/image and upload/readback guards pass. This source has the same tree as
`c575471e`; later documentation commits through `08ba9bb6` leave its code
unchanged. All hosted checks pass at `08ba9bb6`.

Independent review of that head found a remaining source-admission gap: an
unchanged erased assertion could move past a runtime assignment when a separate
runtime edit was present. The original 22 registered controls do not do this.
The candidate now allows runtime edits in only one exact interval between
unchanged proof groups, with bidirectional relocation and ambiguous repeated-token
regressions. Multi-interval controls are conservatively refused. The final
`ef655f82` correction passes fresh native qualification: workspace gate (1,161
tests), solver51, model29, refinement25, full local E2E including extras,
PR conformance, full fast and standard conformance. Each of four fast arms
reports 147 Same / 3,451 functions; each standard arm reports 159 Same /
13,166 functions, with zero unstable/different/infrastructure errors or skipped
projects. Resource-count drift is reported separately (11 fast units, 17
standard units), without changing verdict or diagnostic comparisons.

The host is c7i.4xlarge, native x86-64 Linux, us-east-1; the core image is
the same `85ce0f27` image identified above. Final source/image guards pass.
Artifact `acceptance-audit-bugs-ef655f82-native.tgz`, 53,670,168 bytes, SHA-256
`34c5b337329930e332a7c03c14564a54ba47232e7203a75ac2afb8a5b7e0c7ed`,
passes upload/readback and independent download digest checks. #542 is merged
as `9702cfdd`, with the exact same tree as `ef655f82`. The earlier `9597caad`
aggregate remains evidence only for its own source.

The #540 failed aggregate passes native gate (1,160 Rust tests), solver51,
model29 and production refinement25 before the full managed sequence fails;
PR conformance is unrun. Hosted phase-isolated checks pass. Artifact
`acceptance-tooling-split-d1518341-v3-native.tgz`, 6,665,267 bytes, SHA-256
`004a85a477ba1cd41c195635cc8e39265ff6adbe01032ca08444fcc7191b6d4b`;
source/image and upload/readback guards pass.

| Date | Source | Gate | Result |
|---|---|---|---|
| 2026-10-27 | `d1518341` | Full native local E2E | Failed at ghost-environment stock comparison: generated-file fixture leaked `OUT_DIR` source into an oracle lacking its build script (#540) |
| 2026-10-27 | `08ba9bb6` | Source admission review | Assertion relocation with a separate runtime edit was admitted; source-only reproduction, no Stock invocation or wrong Sail verdict demonstrated |

Earlier runtime/input fixes already merged in #436, #445, #512 and #515 are
not reintroduced by this extraction. Corrections belonging only to unselected
parser, metadata and cache components remain tracked with those components.
The independent #534 envelope cache is not a prerequisite. The only production
Rust change observes supplied configuration homes; no proof source or manifest
changes. The later source-position correction remains subject to the fresh
qualification described above.

## Checked source and runtime

The frozen checkpoint is `3b1cb3623ef17a2c4a99bc8bd3e12e88f1ef63fb`.
The evidence/test changes through `fe8be9ee` preserve its executable, model,
manifest and runner bytes. The independent receipt binds every captured production Rust
source and manifest, distinguishing checked bodies, declaration projections,
reviewed forwarding and surrounding runtime source that remains unproved.

Direct checks use upstream stock Verus `0.2026.10.18.7d82994`, revision
`7d829946231d6413a398f6e4160cdfe951261dad`, Rust `1.99.1` and Z3 `4.16.0`.
The runner validates the pinned archive and every extracted runtime file,
captures canonical Git blobs and invokes stock directly with
`--no-cheating --output-json --num-threads 1`. Sail, its fork and its caches
do not establish these proofs.

| Gate | Current evidence | Remaining |
|---|---|---|
| Captured production-source refinements | All 25 cases pass on both platforms: three positive roots, 22 ordinary failing mutations; counts query 134, inputs 54, authority 163, zero errors; hosted job passes | Service-wide refinement remains open |
| Changed component/composed models | All 29 cases pass on both platforms: four positive roots, 25 ordinary failing mutations; counts 59, 64, 64, 198; hosted job passes | Native observation and production composition obligations remain open |
| Workspace | macOS host: strict clippy and 1,087/1,087 tests. Native Linux full image gate: 1,098/1,098 tests, clippy, doctests, strict rustdoc, dependency policy, layering and generated benchmark page | Hosted combined gate |
| Pinned solver | Native Linux: all 44 tests pass, including faults and cached sessions; macOS focused cached-session tests pass at the earlier unchanged-query checkpoint | Hosted solver suite |
| Checker controls | 20 production-runner and 12 model-runner tests pass; documentation links, formatting and completion guard pass | Hosted checks |
| End to end | Native full run passes all phase entrypoints plus local extra cases, including 73 managed observations, real MCP client listing and repair | Hosted ten-phase aggregate |
| PR conformance | Pass-through, cache-fill, cache-warm and engine each match 33/33 units and compare 311 functions; zero unstable/different/infra errors and zero skipped projects; five units with resource-count drift | Full fast/standard before merge; deep before release |
| Added cost | Bounded native fixture measured below; owner accepts the observed difference and its measurement limits | Broader release performance and attribution remain separate |
| Publication | Native pre-push gates and all 20 hosted checks pass on `fe8be9ee`; PR #362 owns the combined work | Protected merge; hosted checks rerun on the final documentation head |

Linux runs on a dedicated EC2 `c7i.4xlarge` in `us-east-1`. The final full
workspace wrapper takes 108 s; model proofs 254 s, production refinements
197 s, solver 21 s, full local e2e 873 s and PR conformance 107 s. Proof steps
run sequentially with a cached core image and fit the fast-tier job budget on
this host; hosted-runner qualification remains separate. Full local e2e
combines every phase and extra cases; individual CI phases remain separate.

macOS direct checkers take 110.08 s for refinements and 145.48 s for models.
The host gate uses an isolated Cargo home with the existing registry cache.
Counts overlap across proof roots. These execution timings do not measure
Sail's product performance or the cost of the additional acceptance logic.
The 46 ordinary-test skips and 1,100 solver-step skips retain the existing
partition; two compiler-boundary witnesses require their separate frozen inputs.

Raw artifacts remain outside the repository. SHA-256:

| Artifact | Digest |
|---|---|
| macOS production refinement receipt | `0424771e79f2a4839198014034267182c49696486f364c7cf7b3cb9930223d9f` |
| macOS changed-model receipt | `64c543fe0cba032ac546b5c9edffc46210ac6e50814799896b1bcfd991731bb1` |
| Native Linux production refinement receipt | `2f6d90d3a7604765196b0fa3d7709ea8809550e20c3b484e7b70df98864d6ce9` |
| Native Linux changed-model receipt | `22971f3de43d093d7c6d0dcc76e6d3ed7f2cbe6c49bbb22c3c8cb937c0ee7efe` |
| macOS host log | `35c048c4db31d3221a65eac272266ff5b11cf5c168520f26b02ba044bcd99dfe` |
| Native Linux workspace log | `2d0ffbd5119c6206c4589b71efee63beb2ef35d911eb3672863248898a296bd6` |
| Native Linux solver log | `4e3cc6849c7b0d2d371c41c052a4c827744d71fce874cb33b208e23e361ab20c` |
| Native full e2e log | `45722e10fdbf62637d4a2f7cbf2b6feb410dc2e43ccdc938ade5f96977d53ffc` |
| Native PR conformance log | `4b8eb2143bd96700331c0a3b6357f86fab057a00bc3d4ac3012295489094c0a7` |
| Four raw conformance reports | `70c9ac8be3eb4a635a764bcce64626803e3ca09a9ff670f7a4934ca3e74cba67` |


## Failed and interrupted attempts

| Date | Source | Gate | Result |
|---|---|---|---|
| 2026-10-26 | `fe8be9ee` | Detached merge cost guard | Stopped on a +4.09% external proof-edit median; all correctness gates pass. Retained samples expose 50 ms process-wait polling and a smaller internal timing difference; attribution remains unprofiled. Owner accepts this bounded result |
| 2026-10-25 | Query refinement before `953f74a6` | Closed-stderr solver regression | Repeated five-second timeout; captured shim stack and open reader FD while producer blocked writing stderr; fixed by closing the failed reader before joining. No false proof demonstrated |
| 2026-10-25 | Integration development source | Stock-driver compatibility | Unsupported proof-envelope/type and inventory mismatches refused; corrected without scope, resource or timeout relaxation; not qualification |
| 2026-10-25 | Checker development source | Independent assembly/erasure review | Cargo path redirection and a pointer-equality/proof-import shadow mutant exposed missing source-correspondence checks; fixed with reviewed assembly/import inventories and refusal controls. Late build-script injection now refuses after the proof loop |
| 2026-10-25 | `8ba92b01` input-reader source | Broad libtest diagnostics | Global Cargo wrapper caused one configuration refusal; direct-binary run had two failures of unknown cause. A Cargo-runner serial control with isolated Cargo home passes 437/437, two solver cases ignored; final nextest gate above passes independently |
| 2026-10-25 | `9f8085a0` | Native Linux full workspace gate | 1,098 Rust tests pass; rustdoc refuses an unqualified macro-generated API link. Fixed with an explicit public item path; no check weakened |
| 2026-10-25 | Integration candidate | Native Linux preparation | AWS SSO expired before host launch; no native gate or measurement claimed |

The query failed/passed runs, stack/FD captures and separate primitive probes
are indexed by `stderr-ownership-index.json`, SHA-256
`c523f56d3b1ca0e6a11fc8389e4bff7dd89f2ddc9461106b3e02949bb6876d5f`.
The shadow mutant's stock-output SHA-256 is
`1efa76cd7cae16a12bf0bc19bed306fb97d80c1853e612381b04013780d24c72`;
its altered proof view passed while native Rust violated strict order. The
final runner refuses that binding mismatch. A full orchestration control also
checks that a mid-run auto-build file prevents creation of a success receipt.

The isolated input diagnostic stdout SHA-256 is
`cdb9ac13efe690f436a11305b3339827f33b41c252b9fdbe8582336ff333a6d7`;
the focused global-wrapper refusal stdout SHA-256 is
`b69f7c599e619f477994a88710ee9b1214c24025bdc8425b80ef576da7438c1a`.
The earlier broad diagnostics have tool output only; no raw-file digest is
claimed for them.

The stock compile-only observation is documented in
[VI-0035](../verus-issues/VI-0035-no-verify-success.md). Intended compile-only
behavior is not a verifier translation defect. The candidate fixes Sail's
misinterpretation, including effective package options, older private records
and CLI/MCP proof wording ([#367](https://github.com/Chelis-Lang/sail/issues/367)).

The [historical model qualification](evidence-acceptance-models.md) applies to
its stated commits. Checked source bodies and native caller tests do not prove
parser framing, full compiler-input closure, physical observations, truthful
cache origins, retained-request correspondence or complete service composition.
Those remain explicit obligations in
[#368](https://github.com/Chelis-Lang/sail/issues/368).

The failed `9f8085a0` native gate log SHA-256 is
`5defc8d305c11ba90fe804be95fe3b87a11b05720fc1cc1019b3ca28762bbb0e`.

## Full merge qualification

Implementation `fe8be9ee1a3db45db9899caa5ec8706dc28ab8c4` passes full
conformance on native Linux `c7i.4xlarge` in `us-east-1`. The original corpus
selection, comparator, deadlines and baselines are unchanged:

| Suite | Each of pass-through, cache-fill, cache-warm and engine |
|---|---|
| Full fast | 147/147 Same; 3,451 functions; zero unstable/different/infrastructure errors or skipped projects; 11 units with resource-count drift |
| Standard | 159/159 Same; 13,166 functions; zero unstable/different/infrastructure errors or skipped projects; standard command includes its HumanEval mutation controls |

Full fast takes 653 seconds including preparation; standard takes 4,776
seconds. All 20 hosted checks pass on the same implementation head, including
both direct-stock proof suites and the complete end-to-end aggregate.

The same native host measures original main
`4b41c9fd120b762a04e6d5bb3b0da28b1c1cfabc` against the candidate, with the
same pinned stock/fork runtime. Three rounds per version exercise one tiny
Cargo project and its vstd dependency. Each proof edit runs the verifier once
and reuses one dependency on both versions. All samples and validation remain
intact; no refusal or failed sample is discarded.

| Scenario | Baseline external median | Candidate external median | Change |
|---|---:|---:|---:|
| Unchanged | 0.364958 s | 0.364843 s | -0.03% |
| Proof edit | 1.217066 s | 1.266806 s | +4.09% |

These are observations, not an attributed cost of the new validation logic.
The runner times `Popen.wait(timeout=...)`; the measured Python 3.12.3 POSIX
implementation polls with sleeps reaching 50 ms. The external proof-edit gap
is approximately one such interval. Sail's own internal proof-edit medians
are 1.171367 s and 1.199841 s, a 28.474 ms increase over a different timing
boundary. Neither measurement profiles the contributing operations or
establishes a general slowdown. The owner accepts the bounded result on
2026-10-26; release-wide performance remains separately gated.

Raw original artifact:
`experiments/2026-10-25/proof-362-merge-fe8be9ee-durable.tgz` in the private evidence bucket.
SHA-256: `5565452090c829ef098ee139aab4e4800d89fd6c488f9b7aca54fcb31555d8c8`.
The documentation-only checkpoint update preserves all implementation, proof,
manifest and checker bytes qualified here. The later integration with main's
revision-only projection changes native adapters and requires its own fresh
qualification before the protected merge.

## Combined revision-only projection qualification

Combined implementation `c6270f75ab228efbdf30a288308dd9713b4e58f2` integrates main `65462c56562a31bda91f2a20c5b766a41f2f5b51`.
Native x86-64 Linux validation uses a dedicated EC2 c7i.4xlarge in us-east-1.
The workspace gate, direct-stock model proofs, production refinements, pinned
solver faults, all local end-to-end phases plus extra, and PR conformance pass.
147/147 Same in all four arms; 3451 functions per arm; zero unstable/different/infra/skipped.
159/159 Same in all four arms; 13166 functions per arm; zero unstable/different/infra/skipped.
The full original corpus commands, mutation controls and deadlines are unchanged.

The merge retains the actual returned input descriptor beside each digest,
the complete checked read ledger and original-capture projection. Revision-only
callers avoid constructing an unused full snapshot. A missing capture or a
rebound observation revision refuses projection. The 26 focused input tests
and 1,087-test isolated macOS host gate pass before publication. The first
Mac host attempt refused the operator's global Cargo wrapper configuration;
that attempt is not qualification. The fresh direct-stock receipts bind the
combined source, including surrounding native adapters that remain unproved.

The bounded timing observation above remains specific to `fe8be9ee`; no new
performance claim is inferred from this integration or its proof checks.
The service-wide theorem and the named observation/origin obligations remain open.

Raw combined qualification: `experiments/2026-10-26/proof-362-integration-c6270f75-durable.tgz` in the private evidence bucket.
SHA-256: `28098974ddb3c9381ac7b7b12c39ced51d4a42a23955e87809f7a52930f23995`.
The final documentation commit changes only the four status-owning guides
and this record; required hosted checks rerun on that final head.

## Target-kind fixture native binding (#722)

Fresh review of `28f986e7` establishes that `adapter.rs` changes only the
Runtime test fixture field `target_kinds` to `target_metadata`; every
production report-mode delegate remains byte-identical. It explicitly approves
only `MODE_NATIVE_SHA256` advancing from `1534b71a` to
`f1a8fdd6e6cecdc6b1450f04664186d44360cf54b798100210dd61d04a478782`.
The 78 Python checker controls pass with only that in-memory advance, while
two additional native-production delegate mutations refuse. This maintains
source binding without asserting a new Stock proof execution; the broader
implementation gates remain in [the target-kind record](target-kind-binding.md).

The second Runtime JSON fixture update is independently reviewed at
`3b47a7bd`: final exact adapter binding
`cb9e2f940f54aa87d6750279796571b27332187c878f37116a62176eb9298cdf`.
Only the two test-fixture keys differ from main; production bytes, assertions,
authority scope and checker controls remain identical. All 78 checker controls
and seven native Rust tests pass under that exact bounded binding review.

## Runtime URL dependency update, 2026-11-22

The workspace lock still has 299 packages. RUSTSEC-2026-0592 requires
`url` 2.5.9, which requires `form_urlencoded` 1.2.3. These two registry
packages change version and checksum. The package records for the parser's
complete 25-package dependency closure and the acceptance crate's one-package
closure compare equal on both sides of the update. All other locked records,
parser sources, manifests and acceptance operations are unchanged. The
acceptance checker retains its exact root lock digest check.
