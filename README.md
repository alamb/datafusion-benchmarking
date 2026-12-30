# DataFusion Benchmarking

Automated benchmarking infrastructure for [Apache DataFusion](https://github.com/apache/datafusion) and [Apache Arrow-rs](https://github.com/apache/arrow-rs). Triggered via PR comments, executed on GKE Autopilot, results posted back to the PR.

## Architecture

```
GitHub PR comment                        GitHub PR
  "run benchmark tpch"                   (results posted)
        │                                       ▲
        ▼                                       │
┌──────────────────────────────────────────────────────┐
│  Controller Pod (StatefulSet)                        │
│                                                      │
│  ┌──────────────┐       ┌───────────────────────┐   │
│  │ GitHub Poller │       │ Job Reconciler        │   │
│  │ (poll_loop)   │       │ (reconcile_loop)      │   │
│  │               │       │                       │   │
│  │ fetch comments│       │ pending  → create Job │   │
│  │ detect trigger│       │ running  → check K8s  │   │
│  │ insert job    │       │ done     → post result│   │
│  └──────┬────────┘       └───────────┬───────────┘   │
│         │    SQLite                  │               │
│         └──────────┤ benchmark.db ├──┘               │
└──────────────────────────────────────────────────────┘
                           │
                           ▼
                    ┌──────────────┐
                    │  K8s Job     │
                    │  (spot node) │
                    │              │
                    │ clone repo   │
                    │ build & run  │
                    │ post results │
                    └──────────────┘
```

## How It Works

1. The **GitHub poller** scans PR comments every 30s for trigger phrases
2. Valid triggers insert a row into SQLite with status `pending`
3. The **job reconciler** picks up pending rows and creates K8s Jobs
4. Each Job runs on a Performance-class spot node, builds the project, runs benchmarks, and posts results back to the PR
5. A **scheduled CI workflow** benchmarks the latest `main` every 6 hours

## Triggering Benchmarks

Comment on a PR in `apache/datafusion` or `apache/arrow-rs`:

```yaml
run benchmarks
```

Or run specific benchmarks:

```yaml
run benchmark tpch_mem clickbench_partitioned
```

Or run specific benchmark suite with only a subset of commands

```yaml
run benchmark arrow_writer

env:
  BENCH_FILTER: float
```

### Benchmark sharding

```yaml
run benchmark arrow_writer
shards: 4
```

`shards` accepts a value from **1–8**, defaulting to **1**. When set above 1,
multiple benchmark workers execute in parallel, with each worker responsible for
a subset of the benchmark cases. Distributed workers share the same frozen
commit SHAs, and independently clone, build, discover, and measure their
assigned cases.

Omitting `shards` is equivalent to setting it to `1`, resulting in a single
benchmark worker that executes all matching cases.

Existing filters, ref/resource overrides, native execution order, and sequential
baseline/changed measurement continue to apply.

**DataFusion benchmarks are not currently eligible for sharding** because their
mixed harnesses do not provide a uniform way to enumerate individual cases and
execute arbitrary subsets without starting a separate process for each case.
DataFusion requests specifying a shard count greater than 1 therefore fail with
an error.

### Comparing specific branches or commits

By default, benchmarks compare the PR's merge base (baseline) against the PR head (changed). You can override either side with any git ref (branch, tag, or commit SHA) using YAML:

```yaml
run benchmark tpch

baseline:
  ref: v45.0.0
changed:
  ref: v46.0.0
```

You can also set just one side and leave the other as the default:

```yaml
run benchmark tpch
baseline:
  ref: main
```

### Per-side environment variables

Environment variables can be set at three levels:

**Shared** (applies to both baseline and changed):

```yaml
run benchmark tpch
env:
  RUST_LOG: debug
```

**Per-side** (different values for baseline vs changed):

```yaml
run benchmark tpch
baseline:
  env:
    DATAFUSION_RUNTIME_MEMORY_LIMIT: 1G
changed:
  env:
    DATAFUSION_RUNTIME_MEMORY_LIMIT: 2G
```

**Combined** (shared + per-side + custom refs):

```yaml
run benchmark tpch clickbench_1
env:
  RUST_LOG: debug
baseline:
  ref: v45.0.0
  env:
    DATAFUSION_RUNTIME_MEMORY_LIMIT: 1G
changed:
  ref: v46.0.0
  env:
    DATAFUSION_RUNTIME_MEMORY_LIMIT: 2G
```

Per-side env vars override shared env vars when both set the same key.

### Interleaved runs

By default the runner measures every iteration of the baseline, then every iteration of the changed side. A slow period on the node then affects one side only. Interleave mode runs both sides through DataFusion's [`benchmarks/interleave.py`](https://github.com/apache/datafusion/blob/main/benchmarks/interleave.py) instead. One baseline and one branch process run all queries of a benchmark, and the script alternates single iterations between them:

```yaml
run benchmark tpch10 clickbench_partitioned
env:
  BENCH_MODE: interleave
  INTERLEAVE_ITERATIONS: "10"
  INTERLEAVE_MAX_TIME: "60"
```

For each query, the script starts a fresh baseline and changed `benchmark_runner` process. It alternates single iterations between them in ABBA order through `--lockstep-in` / `--lockstep-out`. Each side writes its usual results JSON, so the comparison tables are the same as in a sequential run.

| Variable | Default | Meaning |
|---|---|---|
| `BENCH_MODE` | `sequential` | `sequential` or `interleave`. Any other value fails the job. |
| `INTERLEAVE_ITERATIONS` | `ITERATIONS`, else `10` | `--iterations`: the minimum number of pairs per query. |
| `INTERLEAVE_MAX_TIME` | twice `MAX_TIME`, else unset | `--max-time`: the seconds per query, summed over both sides. With it, a query stops early once the ratio is precise enough. |

`QUERY` and `SIMULATE_LATENCY` work as in a sequential run.

Interleave mode covers `tpch`, `tpch10`, `tpch_mem`, `tpch_mem10`, `clickbench_1`, `clickbench_partitioned`, `clickbench_pushdown` and `clickbench_extended`. It also needs `benchmarks/interleave.py` in the changed checkout, and a `benchmark_runner` on both sides that accepts `--lockstep-in`. Any other benchmark, or a run where one side lacks that support, runs sequentially.

The result comment has a **Mode:** line. It says which mode ran and lists each benchmark that fell back to a sequential run, with the reason. The resource usage of an interleaved run covers both sides together, because both processes run at the same time.

### Pod size and CPU architecture

A run gets the controller's default pod: 12 vCPU, 65Gi of memory, on an ARM `c4a` node. A `resources:` block asks for something else:

```yaml
run benchmark tpch
resources:
  cpu: "16"
  memory: "128Gi"
  arch: arm64
```

Every key is optional, and a key you leave out keeps its default. `arch` is `arm64` or `amd64`, and selects the node's machine family (`c4a` or `c4`).

`cpu` and `memory` are Kubernetes quantities. Requests and limits are set to the same value, which gives the pod Guaranteed QoS, so `cpu` is the number of cores the benchmark gets and `memory` is the point at which it is OOM-killed. Ephemeral storage stays at its own default and cannot be set from a trigger.

Values are checked before the job is queued, and a bad one gets a reply on the PR instead of a pod that never starts:

| Rule | Rejected example |
|---|---|
| `cpu` must be a Kubernetes CPU quantity above zero | `cpu: sixteen`, `cpu: 0` |
| `memory` must be a Kubernetes memory quantity above zero | `memory: 128gi`, `memory: "1 Gi"` |
| `memory` must not use the `m` suffix, which means milli-bytes | `memory: 128m` |
| `arch` must be `arm64` or `amd64` | `arch: x86_64` |
| `cpu` must not be above `MAX_CPU` (default `72`) | `cpu: 720` |
| `memory` must not be above `MAX_MEMORY` (default `576Gi`) | `memory: 5760Gi` |

The two caps are the largest `c4a` shape the Performance compute class offers. Raise them on the controller if the cluster can schedule more.

The pod that ran is reported in each result comment: the **Instance:** line shows the node type and the pod's actual CPU and memory limits, and the **Run configuration** block repeats the `resources:` keys the trigger asked for.

### Forced build settings

DataFusion's release profile sets `lto = true` and `codegen-units = 1`, and the bench profile inherits it. A fat-LTO link peaks at 13-15 GB. The runner pre-builds `benchmark_runner` for both sides at once, and `cargo bench` on a target in the `benchmarks` crate also links that crate's binaries. Parallel fat links can exceed the 65 GiB pod limit, and the pod is then OOM-killed before any query runs.

The runner therefore forces these settings on every cargo build it starts, on both sides:

| Variable | Value | Why |
|---|---|---|
| `CARGO_PROFILE_RELEASE_LTO` | `thin` | About 5 GB per link. Measured within ±1-2% of fat LTO at run time. `off` is about 5% slower. |
| `CARGO_PROFILE_BENCH_LTO` | `thin` | Same, for `cargo bench` builds. |
| `CARGO_BUILD_JOBS` | `5` | Limits parallel compiles and links. Measured on a 12-core host, a build from scratch took 14.0 min at 5 jobs against 11.9 min uncapped. At 3 jobs it took 17.6 min. |

Both sides of a comparison build the same way, so comparisons are unaffected. Absolute timings move by about 1-2% against runs made before this change.

A trigger's `env:` blocks cannot override these three variables. A build that is OOM-killed or times out gives no result at all. The values suit the default build: a run that also asks for debuginfo with `CARGO_PROFILE_RELEASE_DEBUG` makes each rustc much larger and may need the cap lowered in [controller/src/runner/build_env.rs](controller/src/runner/build_env.rs).

### What ran: the Run configuration block

Every comment the runner posts — running, completed, and failed — states what it
is benchmarking: a `Comparing <changed> (<sha>) to <baseline> [diff]` line, and a
collapsed **Run configuration** block holding the refs and env vars in the same
YAML the trigger accepts.

It is re-rendered from the job rather than quoted from the trigger comment,
because the two differ: one `run benchmark tpch clickbench_1` fans out into one
job (and one comment) per name, and a bare `run benchmarks` expands to the repo's
default suite. The block shows what *this* run did, so pasting it back into a PR
comment reproduces that run on its own.

```yaml
run benchmark tpch
env:
  CARGO_BUILD_JOBS: "1"
baseline:
  ref: "v45.0.0"
changed:
  env:
    DATAFUSION_RUNTIME_MEMORY_LIMIT: "2G"
resources:
  memory: "128Gi"
```

Sections with nothing to report are omitted, so an unconfigured run renders as
just its trigger line.

### Peak memory pool reservation

DataFusion records the high-water mark of `MemoryPool::reserved()` per query and
writes it to the results JSON as `pool_peak_bytes`
([apache/datafusion#23985](https://github.com/apache/datafusion/pull/23985)).
The result comment renders it in a **Memory Pool Peaks** section: a per-query
base-vs-changed table, plus the largest peak in each run paired against the peak
RSS the [resource monitor](controller/src/runner/monitor.rs) sampled for the same
invocation.

DataFusion installs the recording pool only when a memory limit is configured, so
the section appears only if you ask for one:

```yaml
run benchmark tpch
env:
  DATAFUSION_RUNTIME_MEMORY_LIMIT: 8G
```

Without a limit nothing is recorded, and the section is omitted rather than
reported as zero. The same applies per side — comparing against a baseline that
predates #23985 renders that column as `n/a` with a note saying why.

Only benchmarks that write a results JSON have pool peaks. The `bench.sh` suites always do. A suite that sets its own limit in SQL (`spill_views` does) records under that limit even without `DATAFUSION_RUNTIME_MEMORY_LIMIT`.

Criterion bench targets never write a results JSON. When you set a memory limit, the section names them in a note, so you can tell "not available for this benchmark" from "nothing recorded". The runner identifies them by the missing results JSON, not by a list of names.

This is measurement only. Nothing asserts a relationship between what the pool
accounts for and what the process actually allocates; operators deliberately
leave in-flight batches untracked, so the gap between the two is expected and is
not gated on.

### View the queue

View the queue:

```
show benchmark queue
```

## Supported Benchmarks

There is no allowlist: any name you pass is scheduled and resolved on the
runner. Names that match a Criterion `[[bench]]` target run via Criterion;
everything else runs through `bench.sh`. A name that matches neither fails on
the runner. The tables below list the benchmarks known to work today.

### DataFusion (standard)

| Benchmark | Description |
| --- | --- |
| `tpch` | TPC-H SF=1 |
| `tpch10` | TPC-H SF=10 |
| `tpch_mem` | TPC-H SF=1 in-memory |
| `tpch_mem10` | TPC-H SF=10 in-memory |
| `topk_tpch` | Top-K TPC-H |
| `clickbench_partitioned` | ClickBench partitioned Parquet |
| `clickbench_extended` | ClickBench extended queries |
| `clickbench_1` | ClickBench single-file Parquet |
| `clickbench_pushdown` | ClickBench pushdown queries |
| `external_aggr` | External aggregation |
| `tpcds` | TPC-DS |
| `smj` | Sort-merge join |
| `sort_pushdown` | Sort pushdown |
| `sort_pushdown_sorted` | Sort pushdown sorted |
| `sort_pushdown_inexact` | Sort pushdown inexact |
| `sort_pushdown_inexact_unsorted` | Sort pushdown inexact unsorted |
| `sort_pushdown_inexact_overlap` | Sort pushdown inexact overlap |
| `wide_schema` | Wide-schema parquet metadata overhead (1024 cols × 256 files; wide vs narrow) |
| `predicate_eval` | Conjunctive (AND) filter-evaluation micro-benchmarks; subgroups exercise adaptive predicate ordering |

### DataFusion (criterion)

`sql_planner`, `in_list`, `case_when`, `aggregate_vectorized`, `aggregate_query_sql`, `with_hashes`, `range_and_generate_series`, `sort`, `left`, `strpos`, `substr_index`, `character_length`, `reset_plan_states`, `replace`, `plan_reuse`

### Arrow-rs (criterion)

`arrow_reader`, `arrow_reader_clickbench`, `arrow_reader_row_filter`, `arrow_statistics`, `arrow_writer`, `array_iter`, `array_from`, `bitwise_kernel`, `boolean_kernels`, `buffer_bit_ops`, `builder`, `cast_kernels`, `comparison_kernels`, `csv_writer`, `coalesce_kernels`, `encoding`, `metadata`, `json-reader`, `ipc_reader`, `take_kernels`, `sort_kernel`, `interleave_kernels`, `union_array`, `variant_builder`, `variant_kernels`, `view_types`, `variant_validation`, `filter_kernels`, `concatenate_kernel`, `row_format`, `zip_kernels`

## Project Structure

Monorepo with npm workspaces (TypeScript) and a Cargo workspace (Rust).

```
package.json               Root npm workspace (infra + services)
Cargo.toml                 Root Cargo workspace (controller)
.github/workflows/         GitHub Actions (deploy, build, CI, scheduled benchmarks)
infra/                     Pulumi stack: GCP resources (GKE, Artifact Registry, IAM)
services/                  Pulumi stack: K8s deployments (controller StatefulSet)
controller/                Rust controller crate
  src/
    main.rs                Entry point — spawns poller + reconciler
    config.rs              Environment-based configuration
    models.rs              SQLite row types, GitHub API types
    github.rs              GitHub REST API client
    github_poller.rs       Comment polling loop
    job_manager.rs         K8s Job lifecycle reconciler
    shard_reporting.rs     Durable Criterion export collection and per-target notifications
    criterion_report.rs    Shared native comparison and per-runner report formatting
    db.rs                  SQLite queries (jobs, seen comments, scan state)
    benchmarks.rs          Trigger parsing (no allowlist — any name is accepted)
  migrations/              SQLite schema
    runner/
      monitor.rs           Peak/avg RSS, CPU and spill sampling per benchmark invocation
      pool_peak.rs         Per-query `pool_peak_bytes` from the results JSON (bench.sh suites)
      interleave.rs        `BENCH_MODE: interleave`: ABBA base/branch runs through `interleave.py`
runner/                    Benchmark runner container (builds project, runs benchmarks, posts results)
queries/                   SQL query files for ClickBench
scripts/                   Legacy benchmark scripts (reference)
```

## Building

```bash
cargo build --manifest-path controller/Cargo.toml
cargo fmt --check --manifest-path controller/Cargo.toml
cargo clippy --manifest-path controller/Cargo.toml -- -D warnings
```

## Testing

```bash
cargo test --manifest-path controller/Cargo.toml
```

The shard-report integration tests exercise the real `critcmp` binary:

```bash
cargo install critcmp --version 0.1.8 --locked
cargo test --workspace -- --include-ignored
```

## Running Locally

The controller needs a GitHub token and a runner image. SQLite is used for state (auto-created).

The token must be a user token, not a GitHub App token, because the controller writes Gists. It needs these permissions:

- For a classic PAT, use the `public_repo` and `gist` scopes. `public_repo` lets the controller post PR comments on the public watched repositories. `gist` lets it create Gists.
- For a fine-grained PAT, give write access to issues and pull requests on the watched repositories, and set **Account permissions → Gists** to **Read and write**.

When a benchmark report is too long for a PR comment, the controller uploads the full comparison to an unlisted Gist owned by the token's account and links it from the comment. Unlisted Gists are not private: anyone with the URL can read them. Without Gist write access, oversized reports show a reporting error instead of the full comparison.

```bash
export GITHUB_TOKEN="ghp_..."
export RUNNER_IMAGE="us-docker.pkg.dev/.../runner:latest"

# Optional overrides (shown with defaults):
export DATABASE_URL="sqlite:///data/benchmark.db"
export WATCHED_REPOS="apache/datafusion:apache/arrow-rs"
export POLL_INTERVAL_SECS=2
export RECONCILE_INTERVAL_SECS=3
export K8S_NAMESPACE="benchmarking"
export DEFAULT_CPU=12
export DEFAULT_MEMORY="65Gi"
export MAX_CPU=72
export MAX_MEMORY="576Gi"

cargo run --manifest-path controller/Cargo.toml
```

Note: the reconciler requires in-cluster K8s access. Outside a cluster it will fail to create jobs. The poller works standalone for testing comment detection.

## Infrastructure

Managed with [Pulumi](https://www.pulumi.com/) (TypeScript), split into two stacks connected via StackReference:

- **`infra`** — GCP resources: GKE Autopilot cluster, Artifact Registry, IAM (controller SA + WI binding)
- **`services`** — K8s resources: namespace, service account, secrets, controller StatefulSet

```bash
npm install          # install all workspace deps from root
cd infra && pulumi preview    # dry-run infra
cd services && pulumi preview # dry-run services
```

The dependency chain is: `infra (pulumi up)` → `build images (docker push)` → `services (pulumi up)`.

Key resources:
- **GKE Autopilot** cluster with Performance-class spot instances
- **Hyperdisk-balanced** ephemeral volumes for fast compilation I/O
- **Artifact Registry** for runner container images
- **Workload Identity Federation** for keyless auth (GitHub Actions + controller pod)

### Bootstrapping

One-time setup for GitHub Actions → GCP authentication:

1. Run `infra/bootstrap.sh` (creates WIF pool, OIDC provider, gha-deployer SA via gcloud)
2. Set the 3 GitHub repo variables printed by the script (`GCP_PROJECT_ID`, `GCP_WORKLOAD_IDENTITY_PROVIDER`, `GCP_SERVICE_ACCOUNT_EMAIL`)
3. `gcloud auth application-default login && cd infra && pulumi up --stack dev`
4. Push to main — GHA takes over from there

## Design

### Job Lifecycle

```
                     ┌─────────┐
   insert_job() ───► │ pending │
                     └────┬────┘
                          │ reconcile_pending()
                          │ create K8s Job
                          ▼
                     ┌─────────┐
                     │ running │
                     └────┬────┘
                          │ reconcile_active()
                          │ check K8s Job status
                    ┌─────┴──────┐
                    ▼            ▼
              ┌───────────┐ ┌────────┐
              │ completed │ │ failed │
              └───────────┘ └────────┘
```

### Component Responsibilities

| Component | Role |
| --- | --- |
| `github_poller` | Poll GitHub API, detect triggers, insert jobs |
| `job_manager` | Create K8s Jobs, monitor status, post results |
| `db` | SQLite persistence (jobs, seen comments, scan state) |
| `benchmarks` | Trigger parsing (no allowlist; benchmarks resolved on the runner) |
| `github` | GitHub REST API client (comments, reactions) |
| `config` | Environment-based configuration |

## Observability

We use [Logfire](https://logfire-us.pydantic.dev/l/join-adriangb/bavCVFu0iw) for tracing and metrics.
