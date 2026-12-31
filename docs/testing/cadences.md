# Background cadences

Implementation notes for ADR-0251 §6. Continuous CI (`.github/workflows/ci.yml`)
keeps a representative fast slice of every heavy gate; the full versions run on
timed cadences in `.github/workflows/background-cadences.yml` (plus the
pre-existing `proptest-nightly.yml`, `graph-examples-nightly.yml`, `metamorphic-nightly.yml` and `plan-work-fuzz-nightly.yml`). Coverage
never shrinks: every cadenced lane is a fuller form of a continuous slice, not
a replacement for it.

## The contract

**A red cadence lane files a ticket; it never blocks a PR.** The continuous
slices remain the merge gates. Ticket filing is manual or bot-driven (the
workflow itself does not open issues); a failing nightly or 6-hourly run is a
next-day fix obligation with the failing run attached, exactly as ADR-0251
Consequences records for the TCK. Scheduled triggers fire on the default
branch only; `workflow_dispatch` runs every lane on a feature branch before
merge.

## Lane → cadence map

| Lane | Continuous slice (ci.yml, blocks PRs) | Background full version | Cadence |
| --- | --- | --- | --- |
| TCK | — (retired with the in-repo harness, ADR-0520; language coverage is the spec-harness lane, ADR-0482, with the ADR-0661 regression gate as its own required check) | — | — |
| Loadtest baselines | `loadtest-baselines` job: fraud + identity in the pinned ADR-0070 Docker env | — (stays continuous, see below) | continuous |
| Baseline image pins (REL8-2081) | `test-baseline-scripts`: the pins' one-home and shape guards | `baseline-image-drift`: Docker Hub vs the pinned pair; files, or comments on, one issue per moved image | nightly 03:30 UTC |
| Loadtest / large fixtures | `loadtest-smoke`: dataset suites at `ci()` scale (0.05), comparator + install.sh harness tests | `large-fixtures`: full-scale (scale=1.0) fraud + identity fixtures (`RELATE_FULL_DATA=1`, release profile) | nightly 03:30 UTC |
| LDBC query latency (ADR-0243/ADR-0244) | `corpus` job step: SF0.1 answer gate (`RELATE_QUERY_LATENCY=1`, answers only, no latency judgement) | `ldbc-sf01`: all 30 queries, `--min-time 5`, p50/mean/p99 report uploaded as an artifact | nightly 03:30 UTC |
| Docker image smoke (ADR-0128) | — (the smoke itself moved fully off the merge path, LABS-310; the `relate-bolt` job keeps the driver smokes, which run against the crate's in-process `serve(&Args)` listener, ADR-0368. The `jepsen` lane does build the stock image per ready PR — see below) | `docker-smoke`: full in-container `make docker` musl build + `docker_smoke.py` | nightly 03:30 UTC |
| wasm | `wasm` job: the two wasm32 `cargo check`s | `wasm-full`: headless-Firefox browser smokes, release-wasm bundle (ADR-0100), API examples | 6-hourly (:17) |
| Multi-OS sweep | `os-smoke` (macOS), `os-filesystem` + `os-surface` (Windows): the OS-dependent delta — storage filesystem depth + one-query surface smokes | `os-sweep` (macOS + Windows): storage depth plus the **complete** surface harness suites (MCP stdio, Bolt, HTTP, CLI e2e bundles) | 6-hourly (:17) |
| Proptest elevated counts | `test` job: storage property suites at the default 256 cases | `proptest-nightly.yml`: 10000 in-memory / 1024 recovery cases (ADR-0268) | nightly 03:00 UTC |
| Open churn peak RSS (ADR-0664) | the fixed-budget `open_peak_transient_bytes` test in the shared integration binary (deterministic) | `open-peak-rss`: `open_peak_rss_churn`, `#[ignore]`d per PR, run with `-- --ignored` (a process RSS reading is not a per-PR check; the gated run pins mimalloc's purge delay to 0, the default-delay run only reports, ADR-1088) | nightly 03:30 UTC |
| Unchecked invariants (ADR-0983) | — (the per-PR `check-invariants` xtask guards the call sites; the checks-on tests are the normal suites) | `unchecked-invariants.yml`: the core, executor and facade tests with the switchable checks compiled out, failing set diffed against a committed list | weekly, Sundays 02:20 UTC |
| Mutation testing (ADR-1014) | — (never per-PR: a full run is hours) | `mutation` job in `background-cadences.yml`: cargo-mutants over the safe-mode validator and the WAL, sharded, judged once over the merged shards against the shrink-only `scripts/mutation-known-missed.txt` (red on a new missed mutant, red on a listed one now caught or gone, red when a shard hits its budget) | weekly, Sundays 04:20 UTC |
| Bug corpus candidates (ADR-1064) | — (a listing, not a check; never gates a PR) | `corpus-candidates` job in `background-cadences.yml`: `scripts/corpus_candidates.py issue` mines the fix and revert commits since the last mined commit, keeps those that change production code and add or change a test function and whose pull request is not already in a `bug.toml`, and replaces the one open issue titled `Bug corpus candidates (weekly miner)` with the list; `contents: read`, the one write is the issue, no secret | weekly, Sundays 04:20 UTC, and manual dispatch |
| Bug corpus monthly lane (ADR-0995) | — (a measurement, not a check; never gates a PR) | `bug-corpus` job in `background-cadences.yml`: materializes the verified switch bugs onto a throwaway tree of the commit, verifies each, then `scripts/corpus_monthly.py gates` runs the ten gates once with every switch off (canaries record reach and trigger) and once more per triggered bug and gate pair with the bug on; one artifact, `results.jsonl` and `report.md`; `contents: read`, no secret | monthly, the 2nd at 05:00 UTC, and manual dispatch |
| Graph examples | (docs lanes) | `graph-examples-nightly.yml` | nightly |
| Metamorphic query mutation | none (new lane; nothing was trimmed from a PR gate) | `metamorphic-nightly.yml`: pinned regression seeds gate, the daily seed explores (ADR-0962) | nightly 03:40 UTC |
| Planning-work fuzzing | `plan_work_fuzz` test: four fixed seeds plus the replay corpus, allocation count per statement byte | `plan-work-fuzz-nightly.yml`: one run-id seed for 20 minutes, first finding fails the lane, files nothing (ADR-0978) | nightly 04:10 UTC |
| Dependency advisories | none (advisory databases move independently of the tree; a PR scan would re-check the same locks; a PR still runs the introduced-by-this-change `advisories-new` gate) | `dependency-advisories.yml`: cargo-deny over both Cargo locks, osv-scanner over every other lock file and manifest, pip-audit over relate-python's pinned extras, Trivy over the product container image built from the root Dockerfile; files, or comments on, one issue | nightly 05:00 UTC |

Runner choice: `os-sweep` runs on the free-tier `macos-latest` /
`windows-latest` runners, not the `windows-16-core` runners the continuous
Windows lanes use. It is a non-gating cadence — a red lane files a ticket,
it never blocks a PR — so the bigger runner's wall-clock saving buys
nothing and the sweep stays on the free tier. The 8 GB ImDisk ramdisk
still fits: the free-tier Windows runner has the same 16 GB of RAM the
continuous lanes size against.

The docker image smoke (LABS-310) is the one cadenced lane whose continuous
slice is `—`: the full in-container `make docker` musl build is a
from-scratch guarantee (~18 min on a cold buildx cache, LABS-144), and a
from-scratch guarantee cannot have a fast continuous slice — a
prebuilt-binary image build would test the packaging path, not the
guarantee. The continuous `relate-bolt` job keeps everything that runs
against the crate's serving entry points (unit suite, official Python
driver smoke, documented examples, JS WebSocket smoke — the standalone
binary is retired, ADR-0368). A red nightly files a ticket like
every other cadence lane.

One later lane re-pays the image build on the merge path on purpose: the
`jepsen` job (LABS-650, full-CI-gated) builds the stock product image on
the runner with the same docker-smoke recipe, because the crash-durability
certification must SIGKILL and WAL-replay the exact artifact users get —
a cargo-built binary would certify the wrong thing. The nightly
`docker-smoke` remains the only from-scratch packaging guarantee and
image smoke; `jepsen` never runs `docker_smoke.py`.

## Reconciliations against the ADR-0251 §6 sketch

ADR-0251 §6 sketched two demotions that the implementation does **not** carry
out (recorded as a Later-references note on ADR-0251, which is immutable):

- **TCK full corpus stayed continuous — until the corpus retired.** §6 moved
  the full corpus nightly on the assumption that it is heavy. ADR-0252 then
  merged the corpora into one `corpus` job with a single corpus-profile
  compile, and the TCK run itself is seconds, so the merge gate kept the full
  3892/3892 check on every PR. The corpus job's TCK and cip-eval steps and
  the in-repo harness have since retired (ADR-0520): the corpora live in the
  spec harness (ADR-0482), which reports language coverage and blocks PRs on
  failing-id regressions (ADR-0661).
- **Loadtest baselines stay continuous.** §6 listed them as nightly, but the
  `loadtest-baselines` job is the ADR-0070/ADR-0071 CI-owned freeze gate —
  envelope comparison only means something on the merge path. Demoting it
  would let a regression land and be discovered a night later, after merge.
  ADR-0070's pinned environment and ADR-0071's freeze workflow are
  untouched.
- **A same-host pair is available per PR, opt-in (REL8-3534).** The frozen
  envelope can sit on a different EPYC SKU than the PR run (ADR-0831), so
  its delta mixes the PR with the hardware. Adding the `loadtest-pair` label
  to a same-repository PR (or dispatching `loadtest-pair.yml` with a PR
  number, or with `base` and `head` as full 40-hex SHAs of two commits already
  on main, for a change that has merged; never both forms) runs the fraud and identity loadtests for the merge commit's first
  parent and then for the merge commit in ONE job on one runner, and posts
  the head-against-base tables as one comment. It reports, never gates; a
  missing side or a host that differs between the two runs renders "not
  comparable" with no verdict. `rounds` alternates base and head for
  drift. The frozen gate above is unchanged.
- **A benchmark run per PR is available, opt-in (REL8-4093).** Adding the
  `bench` label to a same-repository, non-draft PR dispatches the private
  benchmarks workflow (nightly tier: scorecard, LDBC, social-network, LSQB,
  SNAP) twice, for the PR head and for its merge base with main, and comments
  the run links, once per label event: a later push does not re-run it, remove
  and re-add the label for the new head. The records are compared with `dashboard/run.sh compare`; a
  pair that landed on different runner CPUs reads NOT COMPARABLE. The job runs
  under `pull_request_target`, so the workflow on main is the one that runs,
  and it checks out no PR code: the PR is built only in the benchmarks
  repository, after the guard (same repository, not a draft, labelled) passes
  again against the live PR. It needs the `BENCHMARKS_DISPATCH_TOKEN` secret
  (fine-grained, Actions: write on the benchmarks repository only) and warns
  and stops without it. Reporting, never gating.
- **The image pins are checked on a cadence, not gated (REL8-2081).** The
  pins in `scripts/baseline-env.sh` keep the ADR-0071 class stable, so a
  moved upstream tag is not a build failure — the lanes still resolve the
  pinned bytes. It is a security signal: Debian republishes
  `bookworm-slim` every 1-3 weeks (8 repushes in the 16 weeks to
  2026-11-24, security-driven), and a pin left alone accumulates CVEs. The
  nightly `baseline-image-drift` job compares the pinned images (the
  baseline pair and the release workflow's fedora packaging container,
  which `release.yml` spells literally and `test_baseline_image_pins.sh`
  holds equal to the pin) with Docker Hub and files, or comments on, one issue per image (the title names the
  image, not the digest that moved); the re-pin is deliberate — edit the
  home, keep the dated-tag form, dispatch `create-loadtest-baselines`, and
  land both together so the envelopes and the pins describe one
  environment.

## Runtime notes (the ≤ 60 s ambition)

ADR-0251 Consequences sets ≤ 60 s per continuous suite as a design
constraint. Where the cadence split lands each lane:

- **Met by construction:** `failfast` (annotation + at most a `cargo fmt`
  replay), `changes` (path detection).
- **Met where the job content allows:** the trimmed `wasm` job is two
  `cargo check`s against the shared cache; `loadtest-smoke` is a dev-profile
  test run at 5% fixture scale.
- **Cannot meet it, and why:** the `corpus` job pays one optimized
  (corpus-profile) compile of the engine plus the query-latency suite — the compile alone exceeds 60 s on a cold cache, and the LDBC SF0.1
  answer gate adds a 19 MB data load on cold runners. The compile is the
  shared-cost design of ADR-0252 (one build, several gates), not slack.
  `os-smoke`/`os-filesystem`/
  `os-surface` compile the FFI and surface crates on macOS/Windows
  toolchains; the OS-delta dedup (ci-lanes.md) is what keeps them as small
  as they are. These lanes are documented exceptions, not silent drift.

The cadenced lanes have no runtime budget — nightly and 6-hourly exist
precisely so they do not need one.
