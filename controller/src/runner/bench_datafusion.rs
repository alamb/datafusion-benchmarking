//! Unified DataFusion benchmark runner.
//!
//! There is no benchmark allowlist and no per-name classification baked into
//! the controller. For each requested benchmark the runner resolves how to run
//! it at runtime:
//!
//! * If the name is a real Criterion `[[bench]]` target in the `benchmarks`
//!   crate (discovered via `cargo metadata`), it is run with
//!   `cargo bench --bench <name> -- --save-baseline <side>`, enabling whatever
//!   `required-features` that target declares.
//! * Otherwise it is run through `bench.sh run <name>`. `bench.sh` itself runs
//!   most suites through `benchmark_runner`, some through the Criterion SQL
//!   harness (`wide_schema`, …) and the rest through `dfbench`.
//!
//! Comparison is then driven by the artifacts each run actually produced, not
//! by the benchmark name: `results/<side>/*.json` is diffed with
//! `bench.sh compare_detail`, and `target/criterion` baselines are diffed with
//! `critcmp`. A run mixing both families emits both sections.
//!
//! `compare_detail` reports wall time only, so the same `results/<side>/*.json`
//! are additionally read here for `pool_peak_bytes` — see
//! [`pool_peak`](super::pool_peak). The Criterion SQL harness writes the same
//! JSON, without timings, to `results/<side>/criterion/`, which
//! `compare_detail` does not read, so its suites get pool peaks without a
//! second timing table. Criterion `[[bench]]` targets write no such JSON, so
//! they have no pool peaks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::github;
use crate::runner::build_env;
use crate::runner::config::RunnerConfig;
use crate::runner::criterion::{Criterion, Run};
use crate::runner::execution::{execute, partition, CommandHarness, CommandRun};
use crate::sharding::{Shard, ShardSupport};

// Mixed DataFusion harnesses/setup lack uniform discovery and batched subset
// execution. Enable sharding once their adapters implement that shared contract.
pub const SHARD_SUPPORT: ShardSupport = ShardSupport::SingleWorkerOnly(
    "DataFusion setup does not yet support uniform discovery and batched subset execution",
);
use crate::runner::git;
use crate::runner::interleave::{self, BenchMode, InterleaveOptions};
use crate::runner::monitor::{self, ResourceStats};
use crate::runner::pool_peak::{self, BenchPeaks};
use crate::runner::poster::CommentPoster;
use crate::runner::shell;
use crate::runner::trigger;

/// Run DataFusion benchmarks comparing a PR branch to its merge-base.
pub async fn run(config: &RunnerConfig, poster: &CommentPoster) -> Result<()> {
    SHARD_SUPPORT.validate_execution(config.shard)?;
    let repo_url = config.repo_url();
    let benchmarks = &config.benchmarks;
    // Before any clone, so a bad value fails the job at once.
    let mode = interleave::bench_mode(&config.shared_env_vars)?;

    let branch_dir = PathBuf::from("/workspace/datafusion-branch");
    let base_dir = PathBuf::from("/workspace/datafusion-base");
    let bench_dir = PathBuf::from("/workspace/datafusion-bench");

    // Clone and checkout PR branch
    info!("=== Cloning PR branch ===");
    git::clone_shallow(&repo_url, &branch_dir, 200).await?;
    let branch_name = git::checkout_pr(&config.pr_url, &branch_dir).await?;
    let merge_base = git::merge_base(&branch_dir).await?;

    // If a custom changed ref is specified, checkout that instead of PR head
    if let Some(ref changed_ref) = config.changed_ref {
        info!(changed_ref, "=== Checking out custom changed ref ===");
        git::fetch_pr_ref(&config.pr_url, &branch_dir).await?;
        git::fetch_origin(&branch_dir).await?;
        git::checkout(&branch_dir, changed_ref).await?;
    }

    // Determine baseline: custom ref or merge-base
    let baseline_display: String;
    info!("=== Cloning merge-base ===");
    git::clone_shallow(&repo_url, &base_dir, 200).await?;
    if let Some(ref baseline_ref) = config.baseline_ref {
        info!(baseline_ref, "=== Checking out custom baseline ref ===");
        git::fetch_pr_ref(&config.pr_url, &base_dir).await?;
        git::fetch_origin(&base_dir).await?;
        git::checkout(&base_dir, baseline_ref).await?;
        baseline_display = baseline_ref.clone();
    } else {
        git::checkout(&base_dir, &merge_base).await?;
        baseline_display = merge_base.clone();
    }

    // Pre-install stable toolchain to avoid rustup race in parallel builds
    git::rustup_stable().await?;

    // Resolve which requested names are real Criterion bench targets. Anything
    // else runs through bench.sh. Resolved from the branch checkout so a new
    // bench target added in the PR is recognized.
    let requested: Vec<String> = benchmarks.split_whitespace().map(String::from).collect();
    let bench_targets = criterion_bench_targets(&branch_dir.join("benchmarks")).await;
    let is_criterion = |bench: &str| bench_targets.contains_key(bench);
    let any_shell = requested.iter().any(|b| !is_criterion(b));

    // The bench.sh suites run `dfbench` or `benchmark_runner` through
    // `cargo run --release`. Building both up front keeps their compile time
    // out of the monitored benchmark run. Skip entirely for Criterion-only runs.
    let builds = if any_shell {
        info!("=== Compiling bench.sh binaries for PR branch and merge-base in parallel ===");
        let branch_build = shell::spawn_command(
            "cargo",
            &bench_bin_build_args(&branch_dir.join("benchmarks")),
            &branch_dir.join("benchmarks"),
            "/tmp/branch_build.log",
        );
        let base_build = shell::spawn_command(
            "cargo",
            &bench_bin_build_args(&base_dir.join("benchmarks")),
            &base_dir.join("benchmarks"),
            "/tmp/base_build.log",
        );
        Some((branch_build, base_build))
    } else {
        None
    };

    // Post "running" comment
    let uname = shell::uname().await;
    let instance_type = shell::node_instance_type().await;
    let pod_resources = shell::pod_resources();
    let lscpu = shell::lscpu().await;
    let pr_number = config.pr_number()?;

    // Resolve display names for the comparison
    let changed_display = config.changed_ref.as_deref().unwrap_or(&branch_name);
    let changed_sha = git::rev_parse_head(&branch_dir).await?;
    let base_sha = git::rev_parse_head(&base_dir).await?;
    let baseline_label = if config.baseline_ref.is_some() {
        baseline_display.clone()
    } else {
        format!("{} (merge-base)", &base_sha[..7.min(base_sha.len())])
    };

    let comparison = trigger::Comparison {
        repo: &config.repo,
        changed_display,
        changed_sha: &changed_sha,
        baseline_label: &baseline_label,
        base_sha: &base_sha,
    };
    let config_block = trigger::config_block(config, benchmarks);

    let footer = github::issues_footer(config.runner_repo_url.as_deref());
    let running_body = format!(
        "\u{1f916} Benchmark running (GKE) | [trigger]({})\n\
         **Instance:** `{instance_type}` ({pod_resources}) | `{uname}`\n\
         <details><summary>CPU Details (lscpu)</summary>\n\n\
         ```\n\
         {lscpu}\n\
         ```\n\n\
         </details>\n\n\
         {comparison}\n\n\
         {config_block}\
         Results will be posted here when complete{footer}",
        config.comment_url,
        comparison = comparison.line(),
    );
    poster
        .post_comment(&config.repo, pr_number, &running_body)
        .await?;

    // Wait for builds
    if let Some((branch_build, base_build)) = builds {
        info!("=== Waiting for builds ===");
        branch_build
            .await
            .context("branch build task panicked")?
            .context("branch build failed")?;
        base_build
            .await
            .context("base build task panicked")?
            .context("base build failed")?;
        info!("=== Builds complete ===");
    }

    // Set up bench runner from a third checkout (only used by the bench.sh path)
    let bench_benchmarks = bench_dir.join("benchmarks");
    if any_shell {
        info!("=== Setting up bench runner ===");
        git::clone_shallow(&repo_url, &bench_dir, 200).await?;
        git::checkout(&bench_dir, "origin/main").await?;

        // Clean any prior results
        let results_dir = bench_benchmarks.join("results");
        if results_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&results_dir).await;
        }

        // Copy TPC-H expected answer files so bench.sh skips the docker-based copy
        copy_tpch_answers(&bench_benchmarks).await;
    }

    // Run each benchmark
    let mut base_stats_list: Vec<(String, ResourceStats)> = Vec::new();
    let mut branch_stats_list: Vec<(String, ResourceStats)> = Vec::new();
    // Per-query pool peaks, attributed to the invocation that wrote them.
    let mut base_peaks: Vec<BenchPeaks> = Vec::new();
    let mut branch_peaks: Vec<BenchPeaks> = Vec::new();
    // One run covers both sides, so its stats belong to neither column.
    let mut interleaved_stats_list: Vec<(String, ResourceStats)> = Vec::new();
    let mut outcomes: Vec<(String, interleave::Outcome)> = Vec::new();

    let bench_dir_str = bench_benchmarks.to_string_lossy().to_string();

    let baseline_extra_env = config.baseline_env_args();
    let changed_extra_env = config.changed_env_args();

    // Explicit RESULTS_NAME / baseline name ensures bench.sh and Criterion save
    // to a predictable location per side, regardless of branch vs detached HEAD.
    let base_results_name = "HEAD".to_string();
    let bench_branch_name = git::sanitize_branch_name(&branch_name);

    let base_results_dir = bench_benchmarks.join("results").join(&base_results_name);
    let branch_results_dir = bench_benchmarks.join("results").join(&bench_branch_name);

    // Track whether any Criterion baselines were produced per side, so the
    // comparison can pick `critcmp HEAD <branch>` vs a branch-only `critcmp`.
    let mut criterion_base_ok = false;
    let mut criterion_branch_ok = false;

    for bench in &requested {
        if is_criterion(bench) {
            let required_features = bench_targets
                .get(bench)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if matches!(mode, BenchMode::Interleave(_)) {
                outcomes.push((
                    bench.clone(),
                    interleave::Outcome::Sequential {
                        reason: "Criterion benchmarks do not support interleaving".into(),
                    },
                ));
            }
            info!("** Setting up data for criterion bench {bench} **");
            setup_criterion_data(bench, &branch_dir, &base_dir).await?;

            info!("** Running {bench} baseline (criterion) **");
            match run_criterion_side(
                bench,
                &base_dir,
                &base_results_name,
                &config.bench_filter,
                &baseline_extra_env,
                required_features,
                config.shard,
            )
            .await
            {
                Ok(Some(stats)) => {
                    criterion_base_ok = true;
                    base_stats_list.push((bench.clone(), stats));
                }
                Ok(None) => {}
                Err(e) => {
                    // Most likely a new bench target absent on the base — fall
                    // back to a branch-only comparison for it.
                    warn!("Criterion baseline for {bench} failed (new bench?): {e:#}");
                }
            }

            info!("** Running {bench} branch (criterion) **");
            let stats = run_criterion_side(
                bench,
                &branch_dir,
                &bench_branch_name,
                &config.bench_filter,
                &changed_extra_env,
                required_features,
                config.shard,
            )
            .await
            .with_context(|| format!("run {bench} (branch, criterion)"))?;
            if let Some(stats) = stats {
                criterion_branch_ok = true;
                branch_stats_list.push((bench.clone(), stats));
            }
            continue;
        }

        info!("** Creating data if needed for {bench} **");
        cache_data(bench, &bench_dir_str).await?;

        let base = ShellSide {
            label: "base",
            dir: &base_dir,
            results_name: &base_results_name,
            results_dir: &base_results_dir,
            extra_env: &baseline_extra_env,
        };
        let branch = ShellSide {
            label: "branch",
            dir: &branch_dir,
            results_name: &bench_branch_name,
            results_dir: &branch_results_dir,
            extra_env: &changed_extra_env,
        };
        if let BenchMode::Interleave(options) = &mode {
            match run_interleaved(bench, options, &base, &branch, &bench_benchmarks).await? {
                Ok((stats, new_base_peaks, new_branch_peaks)) => {
                    outcomes.push((bench.clone(), interleave::Outcome::Interleaved));
                    base_peaks.extend(new_base_peaks);
                    branch_peaks.extend(new_branch_peaks);
                    if let Some(stats) = stats {
                        interleaved_stats_list.push((bench.clone(), stats));
                    }
                    continue;
                }
                Err(reason) => {
                    warn!("{bench} runs sequentially: {reason}");
                    outcomes.push((bench.clone(), interleave::Outcome::Sequential { reason }));
                }
            }
        }
        for (side, stats_list, peaks) in [
            (&base, &mut base_stats_list, &mut base_peaks),
            (&branch, &mut branch_stats_list, &mut branch_peaks),
        ] {
            let (stats, new_peaks) =
                run_shell_bench(bench, side, &bench_benchmarks, config.shard).await?;
            peaks.extend(new_peaks);
            if let Some(stats) = stats {
                stats_list.push((bench.clone(), stats));
            }
        }
    }

    // Compare and post results, driven by the artifacts that were produced:
    //   - results/*.json (dfbench suites) → `bench.sh compare` + `compare_detail`
    //   - target/criterion baselines (Criterion targets + the bench.sh SQL
    //     harness) → `critcmp`
    let mut report = String::new();

    if any_shell && results_have_json(&bench_benchmarks, &base_results_name).await {
        // Two tables over the same results JSON, differing only in the statistic
        // `compare.py` reduces each query's iterations to:
        //
        //   `compare`        → min  (fastest iteration)
        //   `compare_detail` → mean (and renders min/mean±stddev/max)
        //
        // The verdict table is the min-based one. An A/A run — identical SHAs on
        // both sides, so every reported difference is noise — put the mean-based
        // per-query error at 1.29% median / 4.31% worst and the aggregate at
        // -0.26%, against 0.55% / 3.52% and +0.00% for min:
        // https://github.com/adriangb/datafusion/pull/15#issuecomment-5139405485
        //
        // Both sides run sequentially in one pod, so a slow iteration is usually
        // the node interfering rather than the query; the mean folds that in and
        // the min discards it. `compare_detail` still follows, because the spread
        // it shows is what makes an unstable query legible as unstable instead of
        // as a regression.
        let summary = shell::run_command(
            "./bench.sh",
            &["compare", &base_results_name, &bench_branch_name],
            &bench_benchmarks,
        )
        .await
        .context("bench.sh compare")?;
        report.push_str(&summary);

        let detail = shell::run_command(
            "./bench.sh",
            &["compare_detail", &base_results_name, &bench_branch_name],
            &bench_benchmarks,
        )
        .await
        .context("bench.sh compare_detail")?;
        if !report.is_empty() {
            report.push('\n');
        }
        report.push_str("Distribution per query (min / mean ±stddev / max):\n\n");
        report.push_str(&detail);
    }

    // Criterion output (from either path) lands under <side>/target/criterion.
    criterion_branch_ok = criterion_branch_ok || criterion_dir_present(&branch_dir).await;
    criterion_base_ok = criterion_base_ok || criterion_dir_present(&base_dir).await;
    if criterion_branch_ok {
        let critcmp = if criterion_base_ok {
            // Gather both sides' baselines into one tree, then diff them.
            copy_criterion_baselines(&base_dir, &branch_dir).await;
            shell::run_command(
                "critcmp",
                &[base_results_name.as_str(), bench_branch_name.as_str()],
                &branch_dir,
            )
            .await
            .context("critcmp")?
        } else {
            // No baseline available (e.g. a brand-new bench) — branch-only.
            let mut out = String::from("New benchmark — branch-only Criterion results:\n\n");
            out.push_str(
                &shell::run_command("critcmp", &[bench_branch_name.as_str()], &branch_dir)
                    .await
                    .context("critcmp")?,
            );
            out
        };
        if !report.is_empty() {
            report.push('\n');
        }
        report.push_str(&critcmp);
    }

    let resource_section = format_resource_section(
        &base_stats_list,
        &branch_stats_list,
        &interleaved_stats_list,
    );
    let limit_requested = pool_peak::memory_limit_requested([
        &config.shared_env_vars,
        &config.baseline_env_vars,
        &config.changed_env_vars,
    ]);
    let pool_section = pool_peak::format_pool_peak_section(
        &baseline_label,
        changed_display,
        &requested,
        limit_requested,
        &base_peaks,
        &branch_peaks,
        &base_stats_list,
        &branch_stats_list,
    );
    let result_body = format_result_comment(
        &config.comment_url,
        &comparison.line(),
        &config_block,
        &interleave::mode_section(&mode, &outcomes),
        &report,
        &resource_section,
        &pool_section,
        &instance_type,
        &pod_resources,
        &lscpu,
        &footer,
    );
    poster
        .post_comment(&config.repo, pr_number, &result_body)
        .await?;

    Ok(())
}

/// Discover Criterion `[[bench]]` targets in the `benchmarks` crate via
/// `cargo metadata`, keyed by target name and carrying each target's
/// `required-features`. Returns an empty map on any failure — the caller then
/// treats every name as a `bench.sh` suite (which itself reports unknown
/// names), so a metadata hiccup degrades gracefully rather than misrouting.
async fn criterion_bench_targets(crate_dir: &Path) -> BTreeMap<String, Vec<String>> {
    let out = match shell::run_command(
        "cargo",
        &["metadata", "--no-deps", "--format-version", "1"],
        crate_dir,
    )
    .await
    {
        Ok(out) => out,
        Err(e) => {
            warn!("cargo metadata failed; treating all benches as bench.sh suites: {e:#}");
            return BTreeMap::new();
        }
    };
    parse_bench_targets(&out)
}

/// Extract `bench`-kind targets from `cargo metadata` JSON, keyed by target
/// name and carrying the target's `required-features`.
///
/// The features are load-bearing: cargo refuses to run a bench target whose
/// `required-features` are not enabled, and exits non-zero saying so rather
/// than skipping it. `multi_group_by` in `datafusion-physical-plan` needs
/// `test_utils`, for one. Target names are unique across the workspace in
/// practice, but a collision takes the union of the requirements, because the
/// run selects the target by name across every member.
fn parse_bench_targets(metadata_json: &str) -> BTreeMap<String, Vec<String>> {
    let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata_json) else {
        return targets;
    };
    let Some(packages) = value.get("packages").and_then(|p| p.as_array()) else {
        return targets;
    };
    for pkg in packages {
        let Some(pkg_targets) = pkg.get("targets").and_then(|t| t.as_array()) else {
            continue;
        };
        for target in pkg_targets {
            let is_bench = target
                .get("kind")
                .and_then(|k| k.as_array())
                .map(|kinds| kinds.iter().any(|k| k.as_str() == Some("bench")))
                .unwrap_or(false);
            if !is_bench {
                continue;
            }
            let Some(name) = target.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            let entry = targets.entry(name.to_string()).or_default();
            let required = target
                .get("required-features")
                .and_then(|f| f.as_array())
                .map(Vec::as_slice)
                .unwrap_or_default();
            for feature in required.iter().filter_map(|f| f.as_str()) {
                if !entry.iter().any(|f| f == feature) {
                    entry.push(feature.to_string());
                }
            }
        }
    }
    targets
}

/// The `--features` flag for a Criterion run: `parquet`, which the DataFusion
/// bench targets have always been run with, plus the target's own
/// `required-features`. The run is invoked from the workspace root, where
/// cargo resolves each bare feature name against the members that declare it,
/// so features owned by different packages can be listed together.
fn criterion_features_arg(required_features: &[String]) -> String {
    let mut features = vec!["parquet".to_string()];
    for feature in required_features {
        if !features.contains(feature) {
            features.push(feature.clone());
        }
    }
    format!("--features={}", features.join(","))
}

/// Run a Criterion bench target on one side, saving a named baseline.
///
/// A non-empty `bench_filter` (from the `BENCH_FILTER` env var) is passed
/// through to Criterion as a test-name filter.
async fn run_criterion_side(
    bench: &str,
    side_dir: &Path,
    baseline_name: &str,
    bench_filter: &str,
    extra_env: &[String],
    required_features: &[String],
    shard: Shard,
) -> Result<Option<ResourceStats>> {
    let harness = Criterion {
        bench_args: vec![
            "bench".into(),
            criterion_features_arg(required_features),
            "--bench".into(),
            bench.into(),
        ],
    };
    let plan = Run::new(baseline_name, bench_filter, side_dir, extra_env);
    let plan = partition(&harness, plan, shard, bench).await?;
    execute(&harness, &plan).await
}

/// One side of a `bench.sh` comparison.
struct ShellSide<'a> {
    /// `base` or `branch`, for logs, spill directories and error context.
    label: &'a str,
    /// The side's DataFusion checkout, which holds its prebuilt bench binaries.
    dir: &'a Path,
    /// `RESULTS_NAME` for `bench.sh`: the side's directory under `results/`.
    results_name: &'a str,
    results_dir: &'a Path,
    extra_env: &'a [String],
}

/// Run `bench` on one side with its own spill directory, and return the
/// resource stats and the pool peaks of the results JSON the run wrote.
async fn run_shell_bench(
    bench: &str,
    side: &ShellSide<'_>,
    bench_benchmarks: &Path,
    shard: Shard,
) -> Result<(Option<ResourceStats>, Vec<BenchPeaks>)> {
    info!("** Running {bench} {} **", side.label);
    let spill_dir = PathBuf::from(format!("/workspace/spill-{}-{bench}", side.label));
    let _ = tokio::fs::create_dir_all(&spill_dir).await;
    // The results file name does not follow the benchmark name. So the runner
    // brackets the run and attributes whatever JSON appears to this invocation.
    let before = pool_peak::snapshot_json_files(side.results_dir).await;
    let stats = run_shell_side(
        bench,
        side.dir,
        bench_benchmarks,
        side.results_name,
        &spill_dir,
        side.extra_env,
        shard,
    )
    .await
    .with_context(|| format!("run {bench} ({})", side.label))?;
    let _ = tokio::fs::remove_dir_all(&spill_dir).await;
    let peaks = pool_peak::collect_new(side.results_dir, &before, bench).await;
    Ok((stats, peaks))
}

/// Run `bench` on both sides at once through `interleave.py`.
///
/// The inner `Err` is the reason `bench` cannot interleave on this run. The
/// caller then runs it sequentially. The outer `Err` is a failed run.
#[allow(clippy::type_complexity)]
async fn run_interleaved(
    bench: &str,
    options: &InterleaveOptions,
    base: &ShellSide<'_>,
    branch: &ShellSide<'_>,
    bench_benchmarks: &Path,
) -> Result<std::result::Result<(Option<ResourceStats>, Vec<BenchPeaks>, Vec<BenchPeaks>), String>>
{
    let Some(suite) = interleave::suite(bench, bench_benchmarks).await? else {
        return Ok(Err(
            "the runner has no interleaved form of it (supported: `tpch`, `tpch10`, \
             `tpch_mem`, `tpch_mem10`, `clickbench_1`, `clickbench_partitioned`, \
             `clickbench_pushdown`, `clickbench_extended`)"
                .into(),
        ));
    };
    let script = branch.dir.join("benchmarks/interleave.py");
    let base_bin_dir = base.dir.join("target/release");
    let branch_bin_dir = branch.dir.join("target/release");
    let binary = match interleave::binary(&script, &suite, &base_bin_dir, &branch_bin_dir).await {
        Ok(binary) => binary,
        Err(reason) => return Ok(Err(reason)),
    };

    info!(
        "** Running {bench} base and branch interleaved with {} **",
        binary.name()
    );
    for side in [base, branch] {
        tokio::fs::create_dir_all(side.results_dir)
            .await
            .with_context(|| format!("creating results dir {}", side.results_dir.display()))?;
    }
    let base_file = base.results_dir.join(&suite.results_filename);
    let branch_file = branch.results_dir.join(&suite.results_filename);
    let spill_dir = interleave::spill_dir(bench);
    let _ = tokio::fs::create_dir_all(&spill_dir).await;
    let command = interleave::command(
        &script,
        options,
        &suite,
        binary,
        &interleave::Side {
            bin_dir: &base_bin_dir,
            results_file: &base_file,
            extra_env: base.extra_env,
        },
        &interleave::Side {
            bin_dir: &branch_bin_dir,
            results_file: &branch_file,
            extra_env: branch.extra_env,
        },
        bench_benchmarks,
        &spill_dir,
    );
    let base_before = pool_peak::snapshot_json_files(base.results_dir).await;
    let branch_before = pool_peak::snapshot_json_files(branch.results_dir).await;
    // DataFusion runs on a single worker, so this plan is the identity.
    let plan = partition(&CommandHarness, command, Shard::default(), bench).await?;
    let stats = execute(&CommandHarness, &plan)
        .await
        .with_context(|| format!("run {bench} (interleaved)"))?;
    let _ = tokio::fs::remove_dir_all(&spill_dir).await;
    let base_peaks = pool_peak::collect_new(base.results_dir, &base_before, bench).await;
    let branch_peaks = pool_peak::collect_new(branch.results_dir, &branch_before, bench).await;
    Ok(Ok((stats, base_peaks, branch_peaks)))
}

/// Run a single `bench.sh` benchmark on one side (base or branch).
async fn run_shell_side(
    bench: &str,
    side_dir: &Path,
    bench_benchmarks: &Path,
    results_name: &str,
    spill_dir: &Path,
    extra_env: &[String],
    shard: Shard,
) -> Result<Option<ResourceStats>> {
    let mut args = shell_side_env_args(side_dir, results_name, spill_dir, extra_env);
    args.extend([
        "./bench.sh".to_string(),
        "run".to_string(),
        bench.to_string(),
    ]);
    let command = CommandRun {
        program: "env".into(),
        args,
        cwd: bench_benchmarks.into(),
        spill_dir: Some(spill_dir.into()),
    };
    let plan = partition(&CommandHarness, command, shard, bench).await?;
    execute(&CommandHarness, &plan).await
}

/// `KEY=VALUE` args passed to `env` ahead of `./bench.sh run`. `env` applies
/// them left to right, so the per-side `extra_env` overrides the runner's
/// defaults, and [`build_env`]'s settings come last so nothing overrides them.
fn shell_side_env_args(
    side_dir: &Path,
    results_name: &str,
    spill_dir: &Path,
    extra_env: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        format!("DATAFUSION_DIR={}", side_dir.display()),
        format!("RESULTS_NAME={results_name}"),
        // Suites that bench.sh runs through the Criterion SQL harness read
        // SQL_CARGO_COMMAND; setting it unconditionally is harmless for the
        // dfbench and benchmark_runner suites (which never read it) and saves a named
        // baseline per side for the ones that do, so we can critcmp them.
        format!("SQL_CARGO_COMMAND=cargo bench --bench sql -- --save-baseline {results_name}"),
    ];
    args.extend(extra_env.iter().cloned());
    // After `extra_env`, so a trigger cannot move the spill files away from
    // the directory the monitor samples.
    args.push(spill_tmpdir_arg(spill_dir));
    // Also overrides the trigger's shared `env:` block, which the runner
    // inherits from the pod.
    args.extend(build_env::args());
    args
}

/// `TMPDIR=<spill_dir>` for the benchmark process, so its spill files land in
/// the directory the monitor samples for "Peak spill".
///
/// dfbench and the Criterion SQL harness build their runtime with
/// `DiskManagerBuilder::default()`, which creates its spill directory under
/// `std::env::temp_dir()`, that is `$TMPDIR` or `/tmp`. No DataFusion binary
/// reads a `DATAFUSION_RUNTIME_TEMP_DIRECTORY` env var (runtime settings are
/// not part of `ConfigOptions::from_env`), so `TMPDIR` is the only knob that
/// works for every binary `bench.sh` starts.
///
/// Compilers that run inside the monitored command (`cargo bench --bench sql`)
/// also write to `$TMPDIR`. The monitor only counts DataFusion's own spill
/// directories, so that does not inflate the figure (see
/// `monitor::spill_size`).
fn spill_tmpdir_arg(spill_dir: &Path) -> String {
    format!("TMPDIR={}", spill_dir.display())
}

/// The binaries `bench.sh` runs, in the order the runner builds them.
const BENCH_BINS: [&str; 2] = ["dfbench", "benchmark_runner"];

/// `cargo build` args for every [`BENCH_BINS`] entry that `benchmarks_dir`
/// has a source file for. An old merge-base lacks `benchmark_runner`, and
/// upstream plans to delete `dfbench`, so naming a missing bin would fail the
/// whole build. With neither bin present, the args build the default targets.
fn bench_bin_build_args(benchmarks_dir: &Path) -> Vec<&'static str> {
    let mut args = vec!["build", "--release"];
    for bin in BENCH_BINS {
        if benchmarks_dir.join(format!("src/bin/{bin}.rs")).exists() {
            args.extend(["--bin", bin]);
        }
    }
    args
}

/// Datasets a Criterion bench target needs generated before it can run.
fn required_datasets(bench_name: &str) -> &'static [&'static str] {
    match bench_name {
        "sql_planner" => &["clickbench_partitioned"],
        _ => &[],
    }
}

/// Generate the data a Criterion bench needs, once in the branch checkout, and
/// symlink it into the base checkout so both sides share the same inputs.
async fn setup_criterion_data(bench: &str, branch_dir: &Path, base_dir: &Path) -> Result<()> {
    let datasets = required_datasets(bench);
    if datasets.is_empty() {
        return Ok(());
    }

    let branch_benchmarks = branch_dir.join("benchmarks");
    let bench_dir_str = branch_benchmarks.to_string_lossy().to_string();
    for dataset in datasets {
        info!("Setting up data for {dataset}");
        cache_data(dataset, &bench_dir_str).await?;
    }

    let branch_data = branch_benchmarks.join("data");
    let base_data = base_dir.join("benchmarks/data");
    if branch_data.exists() && !base_data.exists() {
        info!("Symlinking benchmark data into base directory");
        let _ = tokio::fs::symlink(&branch_data, &base_data).await;
    }
    Ok(())
}

/// Copy Criterion baselines from base into the branch target tree so a single
/// `critcmp` invocation can see both sides.
async fn copy_criterion_baselines(base_dir: &Path, branch_dir: &Path) {
    let src = base_dir.join("target/criterion");
    let dst = branch_dir.join("target/criterion");
    if src.exists() {
        let _ = shell::run_command(
            "cp",
            &[
                "-r",
                &format!("{}/.", src.to_string_lossy()),
                &dst.to_string_lossy(),
            ],
            Path::new("/"),
        )
        .await;
    }
}

/// Whether `<side>/target/criterion` exists (i.e. a Criterion run wrote there).
async fn criterion_dir_present(side_dir: &Path) -> bool {
    tokio::fs::metadata(side_dir.join("target/criterion"))
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

/// Whether the base side produced any `results/<name>/*.json` (dfbench suites).
async fn results_have_json(bench_benchmarks: &Path, results_name: &str) -> bool {
    let dir = bench_benchmarks.join("results").join(results_name);
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.path().extension().and_then(|e| e.to_str()) == Some("json") {
            return true;
        }
    }
    false
}

/// Copy TPC-H answer files from the baked-in location into the benchmark data dirs.
async fn copy_tpch_answers(bench_dir: &Path) {
    let answers_src = Path::new("/data/tpch-answers");
    if !answers_src.exists() {
        return;
    }
    for sf in &["1", "10"] {
        let dest = bench_dir.join(format!("data/tpch_sf{sf}/answers"));
        let _ = tokio::fs::create_dir_all(&dest).await;
        let _ = shell::run_command(
            "cp",
            &[
                "-r",
                &format!("{}/.", answers_src.to_string_lossy()),
                &dest.to_string_lossy(),
            ],
            Path::new("/"),
        )
        .await;
    }
}

/// Where the runner image installs the cache-aware data generation wrapper.
const CACHE_DATA_SCRIPT: &str = "/scripts/cache_data.sh";

/// Generate `bench`'s data, from the cache when it has a copy, via
/// [`CACHE_DATA_SCRIPT`].
///
/// A failure is returned, not logged and dropped: running queries on missing
/// data fails later with a misleading query-level error (e.g.
/// `SELECT COUNT(*) > 0 from lineitem` returning `false`).
async fn cache_data(bench: &str, bench_dir: &str) -> Result<()> {
    generate_data(Path::new(CACHE_DATA_SCRIPT), bench, Path::new(bench_dir)).await
}

/// [`cache_data`] with the wrapper's path injectable, for tests. Falls back to
/// `bench.sh data` when the wrapper is absent (e.g. outside the runner image).
async fn generate_data(cache_script: &Path, bench: &str, bench_dir: &Path) -> Result<()> {
    let result = if cache_script.exists() {
        shell::run_command(
            &cache_script.to_string_lossy(),
            &[bench, &bench_dir.to_string_lossy()],
            bench_dir,
        )
        .await
    } else {
        shell::run_command("./bench.sh", &["data", bench], bench_dir).await
    };
    result
        .map(drop)
        .with_context(|| format!("data generation failed for {bench} (`bench.sh data {bench}`)"))
}

/// Build the resource usage section from collected stats.
fn format_resource_section(
    base_stats: &[(String, ResourceStats)],
    branch_stats: &[(String, ResourceStats)],
    interleaved_stats: &[(String, ResourceStats)],
) -> String {
    let mut section = String::new();
    for (bench, stats) in interleaved_stats {
        section.push_str(&monitor::format_resource_comment(
            &format!("{bench} \u{2014} base and branch (interleaved)"),
            stats,
        ));
        section.push('\n');
    }
    for (bench, stats) in base_stats {
        section.push_str(&monitor::format_resource_comment(
            &format!("{bench} \u{2014} base (merge-base)"),
            stats,
        ));
        section.push('\n');
    }
    for (bench, stats) in branch_stats {
        section.push_str(&monitor::format_resource_comment(
            &format!("{bench} \u{2014} branch"),
            stats,
        ));
        section.push('\n');
    }
    section
}

/// Format the result comment body.
///
/// `comparison` and `config_block` restate what was run — the same two lines
/// the "running" comment opened with — so the result stands on its own instead
/// of only linking back to the trigger.
///
/// `pool_section` is empty whenever no side recorded a `pool_peak_bytes` and
/// there is nothing to explain — the default, since runs set no memory limit
/// unless the trigger comment asks for one. Its `<details>` block is then
/// omitted entirely, leaving the comment as it was before the section existed.
/// With a limit set, a Criterion-based benchmark (which records no peaks) gets
/// a note there instead of silently producing nothing.
#[allow(clippy::too_many_arguments)]
fn format_result_comment(
    comment_url: &str,
    comparison: &str,
    config_block: &str,
    mode_section: &str,
    report: &str,
    resource_section: &str,
    pool_section: &str,
    instance_type: &str,
    pod_resources: &str,
    lscpu: &str,
    footer: &str,
) -> String {
    let pool_block = if pool_section.is_empty() {
        String::new()
    } else {
        format!(
            "<details><summary>Memory Pool Peaks</summary>\n\n\
             {pool_section}\
             </details>\n\n"
        )
    };
    format!(
        "\u{1f916} Benchmark completed (GKE) | [trigger]({comment_url})\n\n\
         **Instance:** `{instance_type}` ({pod_resources})\n\n\
         {comparison}\n\n\
         {config_block}\
         {mode_section}\
         <details><summary>CPU Details (lscpu)</summary>\n\n\
         ```\n\
         {lscpu}\n\
         ```\n\n\
         </details>\n\n\
         <details><summary>Details</summary>\n\
         <p>\n\n\
         ```\n\
         {report}\
         ```\n\n\
         </p>\n\
         </details>\n\n\
         {pool_block}\
         <details><summary>Resource Usage</summary>\n\n\
         {resource_section}\
         </details>\n\
         {footer}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Value of the last `KEY=VALUE` assignment to `key` in `env_args`.
    fn last_assignment(env_args: &[String], key: &str) -> Option<String> {
        env_args.iter().rev().find_map(|a| {
            a.split_once('=')
                .filter(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn result_comment_format() {
        let comment = format_result_comment(
            "https://example.com/comment",
            "Comparing my-branch (aaa) to bbb (merge-base) [diff](https://example.com/diff)",
            "<details><summary>Run configuration</summary>\n\n```yaml\nrun benchmark tpch\n```\n\n</details>\n\n",
            "**Mode:** sequential\n\n",
            "test report\n",
            "resources\n",
            "",
            "c4a-standard-48",
            "12 vCPU / 65 GiB",
            "lscpu output",
            "",
        );
        assert!(comment.contains("Benchmark completed"));
        assert!(comment.contains("[trigger](https://example.com/comment)"));
        assert!(comment.contains("test report"));
        assert!(comment.contains("<details>"));
        assert!(comment.contains("Resource Usage"));
        assert!(comment.contains("resources"));
        assert!(comment.contains("c4a-standard-48"));
        assert!(comment.contains("12 vCPU / 65 GiB"));
        assert!(comment.contains("lscpu output"));
        // Nothing recorded a pool peak — the section is absent, not empty.
        assert!(!comment.contains("Memory Pool Peaks"));
    }

    #[test]
    fn result_comment_restates_what_was_run() {
        // A result comment should be readable without opening the trigger.
        let comment = format_result_comment(
            "https://example.com/comment",
            "Comparing my-branch (aaa) to bbb (merge-base) [diff](https://example.com/diff)",
            "<details><summary>Run configuration</summary>\n\n```yaml\nrun benchmark tpch\nbaseline:\n  ref: \"v45.0.0\"\n```\n\n</details>\n\n",
            "**Mode:** sequential\n\n",
            "test report\n",
            "resources\n",
            "",
            "c4a-standard-48",
            "12 vCPU / 65 GiB",
            "lscpu output",
            "",
        );
        assert!(comment.contains("Comparing my-branch (aaa) to bbb (merge-base)"));
        assert!(comment.contains("<details><summary>Run configuration</summary>"));
        assert!(comment.contains("run benchmark tpch"));
        assert!(comment.contains("ref: \"v45.0.0\""));
        // Stated up front, before the results themselves.
        assert!(comment.find("Run configuration").unwrap() < comment.find("test report").unwrap());
        // The mode follows the configuration, also ahead of the results.
        let mode = comment.find("**Mode:** sequential").unwrap();
        assert!(comment.find("Run configuration").unwrap() < mode);
        assert!(mode < comment.find("test report").unwrap());
    }

    #[test]
    fn result_comment_includes_pool_section_when_recorded() {
        let comment = format_result_comment(
            "https://example.com/comment",
            "Comparing my-branch (aaa) to bbb (merge-base) [diff](https://example.com/diff)",
            "",
            "**Mode:** sequential\n\n",
            "test report\n",
            "resources\n",
            "pool peaks table\n",
            "c4a-standard-48",
            "12 vCPU / 65 GiB",
            "lscpu output",
            "",
        );
        assert!(comment.contains("<details><summary>Memory Pool Peaks</summary>"));
        assert!(comment.contains("pool peaks table"));
        // Sits between the wall-time report and the run-wide resource sampling.
        let pool = comment.find("Memory Pool Peaks").unwrap();
        assert!(pool > comment.find("test report").unwrap());
        assert!(pool < comment.find("Resource Usage").unwrap());
    }

    #[test]
    fn parse_bench_targets_picks_bench_kind() {
        let json = r#"{
            "packages": [
                {"targets": [
                    {"name": "dfbench", "kind": ["bin"]},
                    {"name": "sql_planner", "kind": ["bench"]},
                    {"name": "sql", "kind": ["bench"]},
                    {"name": "datafusion-benchmarks", "kind": ["lib"]}
                ]}
            ]
        }"#;
        let targets = parse_bench_targets(json);
        assert!(targets.contains_key("sql_planner"));
        assert!(targets.contains_key("sql"));
        assert!(!targets.contains_key("dfbench"));
        assert!(!targets.contains_key("datafusion-benchmarks"));
    }

    /// A target that declares `required-features` carries them through, so the
    /// run can enable them. `multi_group_by` failed both sides of
    /// apache/datafusion#23648 because `test_utils` was dropped here.
    #[test]
    fn parse_bench_targets_carries_required_features() {
        let json = r#"{
            "packages": [
                {"targets": [
                    {"name": "sql_planner", "kind": ["bench"]},
                    {
                        "name": "multi_group_by",
                        "kind": ["bench"],
                        "required-features": ["test_utils"]
                    }
                ]}
            ]
        }"#;
        let targets = parse_bench_targets(json);
        assert_eq!(targets["multi_group_by"], vec!["test_utils".to_string()]);
        assert!(targets["sql_planner"].is_empty());
    }

    /// Two packages naming the same bench target contribute both requirements,
    /// because `--bench <name>` selects across the whole workspace.
    #[test]
    fn parse_bench_targets_unions_colliding_names() {
        let json = r#"{
            "packages": [
                {"targets": [
                    {"name": "shared", "kind": ["bench"], "required-features": ["a"]}
                ]},
                {"targets": [
                    {"name": "shared", "kind": ["bench"], "required-features": ["a", "b"]}
                ]}
            ]
        }"#;
        assert_eq!(
            parse_bench_targets(json)["shared"],
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn parse_bench_targets_handles_garbage() {
        assert!(parse_bench_targets("not json").is_empty());
        assert!(parse_bench_targets("{}").is_empty());
    }

    #[test]
    fn criterion_features_arg_appends_required_features() {
        assert_eq!(criterion_features_arg(&[]), "--features=parquet");
        assert_eq!(
            criterion_features_arg(&["test_utils".to_string()]),
            "--features=parquet,test_utils"
        );
        // A target that requires `parquet` itself does not repeat it.
        assert_eq!(
            criterion_features_arg(&["parquet".to_string()]),
            "--features=parquet"
        );
    }

    #[test]
    fn required_datasets_sql_planner() {
        assert_eq!(
            required_datasets("sql_planner"),
            &["clickbench_partitioned"]
        );
    }

    #[test]
    fn required_datasets_unknown_is_empty() {
        assert!(required_datasets("wide_schema").is_empty());
    }

    fn side_env(extra_env: &[&str]) -> Vec<String> {
        let extra_env: Vec<String> = extra_env.iter().map(|s| s.to_string()).collect();
        shell_side_env_args(
            Path::new("/workspace/base"),
            "HEAD",
            Path::new("/workspace/spill"),
            &extra_env,
        )
    }

    #[test]
    fn shell_side_env_forces_build_settings() {
        let args = side_env(&["RUST_LOG=debug"]);
        assert_eq!(
            last_assignment(&args, "CARGO_PROFILE_BENCH_LTO").as_deref(),
            Some("thin")
        );
        assert_eq!(
            last_assignment(&args, "CARGO_BUILD_JOBS").as_deref(),
            Some("5")
        );
        assert_eq!(
            last_assignment(&args, "SQL_CARGO_COMMAND").as_deref(),
            Some("cargo bench --bench sql -- --save-baseline HEAD")
        );
        assert_eq!(last_assignment(&args, "RUST_LOG").as_deref(), Some("debug"));
    }

    #[test]
    fn shell_side_env_trigger_cannot_override_build_settings() {
        // Per-side env comes through `extra_env`. The shared env block is
        // inherited, and any explicit arg overrides it, so the forced args
        // win over both.
        let args = side_env(&[
            "CARGO_PROFILE_BENCH_LTO=fat",
            "CARGO_PROFILE_RELEASE_LTO=fat",
            "CARGO_BUILD_JOBS=12",
        ]);
        assert_eq!(
            last_assignment(&args, "CARGO_PROFILE_BENCH_LTO").as_deref(),
            Some("thin")
        );
        assert_eq!(
            last_assignment(&args, "CARGO_BUILD_JOBS").as_deref(),
            Some("5")
        );
        assert_eq!(
            last_assignment(&args, "CARGO_PROFILE_RELEASE_LTO").as_deref(),
            Some("thin")
        );
    }

    #[test]
    fn shell_side_env_per_side_env_still_applies() {
        let args = side_env(&["DATAFUSION_RUNTIME_MEMORY_LIMIT=2G"]);
        assert_eq!(
            last_assignment(&args, "DATAFUSION_RUNTIME_MEMORY_LIMIT").as_deref(),
            Some("2G")
        );
    }

    #[test]
    fn shell_side_env_points_tmpdir_at_spill_dir() {
        // A trigger's TMPDIR must not move spill files away from the
        // directory the monitor samples.
        let args = side_env(&["TMPDIR=/elsewhere"]);
        assert_eq!(
            last_assignment(&args, "TMPDIR").as_deref(),
            Some("/workspace/spill")
        );
        // Nothing reads this var, so the runner no longer sets it.
        assert_eq!(
            last_assignment(&args, "DATAFUSION_RUNTIME_TEMP_DIRECTORY"),
            None
        );
    }

    #[test]
    fn bench_bin_build_args_skips_missing_bins() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(bench_bin_build_args(dir.path()), ["build", "--release"]);

        let bin_dir = dir.path().join("src/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(bin_dir.join("benchmark_runner.rs"), "").unwrap();
        assert_eq!(
            bench_bin_build_args(dir.path()),
            ["build", "--release", "--bin", "benchmark_runner"]
        );

        std::fs::write(bin_dir.join("dfbench.rs"), "").unwrap();
        assert_eq!(
            bench_bin_build_args(dir.path()),
            [
                "build",
                "--release",
                "--bin",
                "dfbench",
                "--bin",
                "benchmark_runner"
            ]
        );
    }

    /// Write an executable script into `dir`.
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn failed_wrapper_returns_error_naming_step_and_generator_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            "cache_data.sh",
            "echo 'tpcgen-cli could not be found' >&2; exit 1",
        );

        let err = generate_data(&script, "tpch", dir.path())
            .await
            .expect_err("a failed data step must be an error");
        let msg = format!("{err:#}");
        assert!(msg.starts_with("data generation failed for tpch"), "{msg}");
        assert!(msg.contains("tpcgen-cli could not be found"), "{msg}");
    }

    #[tokio::test]
    async fn failed_bench_sh_fallback_returns_error_with_generator_output() {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "bench.sh",
            "echo \"no generator for $2\" >&2; exit 1",
        );
        let missing_wrapper = dir.path().join("no-such-cache_data.sh");

        let err = generate_data(&missing_wrapper, "tpch", dir.path())
            .await
            .expect_err("a failed bench.sh data must be an error");
        assert!(format!("{err:#}").contains("no generator for tpch"));
    }

    #[tokio::test]
    async fn successful_wrapper_returns_ok() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), "cache_data.sh", "echo \"Cache HIT: $1\"");

        generate_data(&script, "tpch", dir.path()).await.unwrap();
    }

    /// What `bench.sh data` does for a name it has no branch for: print this
    /// line (then usage) on stdout and exit 1.
    const UNKNOWN_DATA_BENCH_SH: &str =
        r#"echo "Error: unknown benchmark '$2' for data generation"; echo "usage..."; exit 1"#;

    /// Outcome of one run of the real `runner/cache_data.sh`.
    struct ScriptRun {
        success: bool,
        stdout: String,
        /// `bench-cache` invocations, one per line (`download …`, `upload …`).
        cache_calls: String,
    }

    /// Run `runner/cache_data.sh tpch <dir>` against a stub `bench.sh` with
    /// `bench_sh_body`, and a stub `bench-cache` whose download always misses.
    fn run_cache_data_script(bench_sh_body: &str, bucket: Option<&str>) -> ScriptRun {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls = dir.path().join("cache_calls");
        write_script(dir.path(), "bench.sh", bench_sh_body);
        write_script(
            &bin,
            "bench-cache",
            &format!(
                "echo \"$1\" >> '{}'; [ \"$1\" = download ] && exit 1; exit 0",
                calls.display()
            ),
        );

        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../runner/cache_data.sh");
        let mut cmd = std::process::Command::new("bash");
        cmd.arg(&script)
            .args(["tpch", &dir.path().to_string_lossy()])
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env_remove("DATA_CACHE_BUCKET");
        if let Some(bucket) = bucket {
            cmd.env("DATA_CACHE_BUCKET", bucket);
        }
        let out = cmd.output().unwrap();
        ScriptRun {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            cache_calls: std::fs::read_to_string(&calls).unwrap_or_default(),
        }
    }

    #[test]
    fn cache_data_script_fails_on_unknown_benchmark() {
        for bucket in [None, Some("bucket")] {
            let run = run_cache_data_script(UNKNOWN_DATA_BENCH_SH, bucket);
            assert!(!run.success, "bucket={bucket:?}: {}", run.stdout);
            assert!(
                run.stdout.contains("unknown benchmark 'tpch'"),
                "{}",
                run.stdout
            );
            assert!(!run.cache_calls.contains("upload"), "{}", run.cache_calls);
        }
    }

    #[test]
    fn cache_data_script_fails_on_generation_failure() {
        for bucket in [None, Some("bucket")] {
            let run =
                run_cache_data_script("echo 'tpcgen-cli could not be found' >&2; exit 1", bucket);
            assert!(!run.success, "bucket={bucket:?}");
            assert!(!run.cache_calls.contains("upload"), "{}", run.cache_calls);
        }
    }

    #[test]
    fn cache_data_script_uploads_generated_data_on_miss() {
        let run = run_cache_data_script("echo generated", Some("bucket"));
        assert!(run.success, "{}", run.stdout);
        assert!(run.stdout.contains("Cache MISS: tpch"), "{}", run.stdout);
        assert_eq!(run.cache_calls, "download\nupload\n");
    }
}
