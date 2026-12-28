//! Benchmark runner entry point.
//!
//! Parses environment variables, dispatches to the appropriate benchmark
//! workflow, and posts error comments on failure.

use anyhow::Result;
use tracing::{error, info};

use benchmark_controller::github;
use benchmark_controller::runner::config::{BenchType, PosterMode, RunnerConfig};
use benchmark_controller::runner::poster::CommentPoster;
use benchmark_controller::runner::{bench_arrow, bench_datafusion, build_env, shell, trigger};

#[tokio::main]
async fn main() {
    // Initialize tracing
    let logfire = logfire::configure()
        .with_service_name("benchmark-runner")
        .send_to_logfire(logfire::config::SendToLogfire::IfTokenPresent)
        .with_console(Some(logfire::config::ConsoleOptions::default()))
        .finish()
        .expect("failed to configure tracing");
    let _logfire_guard = logfire.shutdown_guard();

    // Initialize the output log file
    let _ = tokio::fs::write(shell::OUTPUT_FILE, b"").await;

    // Parse config
    let config = match RunnerConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "failed to parse runner config");
            std::process::exit(1);
        }
    };

    // Set up sccache if configured
    config.setup_sccache();

    // Force the LTO mode and job cap every cargo build runs with.
    build_env::apply();

    info!(
        bench_type = ?config.bench_type,
        pr_url = %config.pr_url,
        benchmarks = %config.benchmarks,
        "starting benchmark runner"
    );

    let poster = config.build_poster();

    if let Err(e) = run_benchmark(&config, &poster).await {
        // `{:#}` walks the context chain. The outermost context names only the
        // step ("run multi_group_by (branch, criterion)"); the command's own
        // stderr, which says what actually went wrong, is further down it.
        error!(error = %format!("{e:#}"), "benchmark failed");
        // The chain above carries the command's full output and can be long.
        // Repeat the failed step on its own last, so a log tail (the
        // controller's failure comment quotes one) still names it.
        let step = failed_step(&e);
        error!(step, "failed step");
        if runner_posts_failure_comment(&config.poster_mode, config.bench_type) {
            post_error_comment(&config, &poster, &step).await;
        }
        std::process::exit(1);
    }

    // Log sccache stats if enabled
    shell::log_sccache_stats().await;
}

/// One line naming what failed: the error's outermost context. An error with
/// no context is a command's own message, whose output follows its first line.
fn failed_step(e: &anyhow::Error) -> String {
    e.to_string()
        .lines()
        .next()
        .filter(|line| !line.trim().is_empty())
        .unwrap_or("unknown step")
        .to_string()
}

/// Proxy-mode runs are reconciled by the controller, which owns their
/// terminal failure notification. Direct runs have no controller job record.
/// Arrow uses its shared report formatter for direct failures.
fn runner_posts_failure_comment(poster_mode: &PosterMode, bench_type: BenchType) -> bool {
    bench_type != BenchType::ArrowCriterion && matches!(poster_mode, PosterMode::Direct { .. })
}

async fn run_benchmark(config: &RunnerConfig, poster: &CommentPoster) -> Result<()> {
    match config.bench_type {
        BenchType::Datafusion | BenchType::MainTracking => {
            bench_datafusion::run(config, poster).await
        }
        BenchType::ArrowCriterion => bench_arrow::run(config, poster).await,
    }
}

/// `step` is the error's outermost context, e.g. "data generation failed for
/// tpch (`bench.sh data tpch`)", so the comment says which step failed rather
/// than leaving the reader to infer it from the log tail.
async fn post_error_comment(config: &RunnerConfig, poster: &CommentPoster, step: &str) {
    let tail = shell::tail_log(20).await;

    // A failure can happen before either checkout resolves, so there is no
    // comparison line here — just the requested configuration.
    let bench_names = match config.bench_type {
        BenchType::ArrowCriterion => config.bench_name.as_str(),
        _ => config.benchmarks.as_str(),
    };
    let config_block = trigger::config_block(config, bench_names);

    let footer = github::issues_footer(config.runner_repo_url.as_deref());
    let body = format!(
        "Benchmark for [this request]({}) failed: {step}\n\n\
         {config_block}\
         Last 20 lines of output:\n\
         <details><summary>Click to expand</summary>\n\n\
         ```\n\
         {tail}\n\
         ```\n\n\
         </details>{footer}",
        config.comment_url,
    );

    let pr_number = match config.pr_number() {
        Ok(n) => n,
        Err(e) => {
            error!(error = %e, "cannot post error comment: failed to parse PR number");
            return;
        }
    };

    if let Err(e) = poster.post_comment(&config.repo, pr_number, &body).await {
        error!(error = %e, "failed to post error comment");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_runners_leave_failure_comments_to_the_controller() {
        let mode = PosterMode::Proxy {
            controller_url: "http://controller".to_string(),
            job_id: "1".to_string(),
            token: "token".to_string(),
        };

        assert!(!runner_posts_failure_comment(&mode, BenchType::Datafusion));
    }

    #[test]
    fn direct_runners_post_their_own_failure_comments() {
        let mode = PosterMode::Direct {
            github_token: "token".to_string(),
        };

        assert!(runner_posts_failure_comment(&mode, BenchType::Datafusion));
        assert!(runner_posts_failure_comment(&mode, BenchType::MainTracking));
        assert!(!runner_posts_failure_comment(
            &mode,
            BenchType::ArrowCriterion
        ));
    }

    #[test]
    fn failed_step_is_the_outermost_context_on_one_line() {
        let e = anyhow::anyhow!("bench.sh data tpch exited with code 1\nstdout:\nstderr:\nboom")
            .context("data generation failed for tpch (`bench.sh data tpch`)");
        assert_eq!(
            failed_step(&e),
            "data generation failed for tpch (`bench.sh data tpch`)"
        );

        let bare = anyhow::anyhow!("cargo exited with code 101\nstdout:\n...");
        assert_eq!(failed_step(&bare), "cargo exited with code 101");

        let empty = anyhow::anyhow!("");
        assert_eq!(failed_step(&empty), "unknown step");
    }
}
