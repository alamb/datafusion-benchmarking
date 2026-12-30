//! Interleaved base/branch runs through DataFusion's `benchmarks/interleave.py`.
//!
//! This is the default mode. A sequential run measures every iteration of the
//! base, then every iteration of the branch, so a slow period on the node lands
//! on one side only. In interleave mode the runner starts one base and one
//! branch process per benchmark, and `interleave.py` alternates single
//! iterations between them in ABBA order through `--lockstep-in` /
//! `--lockstep-out`. Each side still writes its usual `-o` JSON, so
//! `bench.sh compare` reads the result as usual.
//!
//! A trigger comment controls the mode through its shared `env:` block:
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `BENCH_MODE` | `interleave` | `sequential` or `interleave` |
//! | `INTERLEAVE_ITERATIONS` | `ITERATIONS`, else `10` | `--iterations`: minimum pairs per query |
//! | `INTERLEAVE_MAX_TIME` | twice `MAX_TIME`, else unset | `--max-time`: seconds per query, both sides |
//!
//! Interleave mode needs `interleave.py` in the branch checkout and a
//! `benchmark_runner` that accepts `--lockstep-in` on both sides (see
//! [`check_support`]). It covers only the [`suite`]s below. Any other
//! benchmark, or a checkout without that support, runs sequentially, and the
//! result comment says so for each benchmark.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::runner::execution::CommandRun;
use crate::runner::shell;

pub const MODE_VAR: &str = "BENCH_MODE";
pub const ITERATIONS_VAR: &str = "INTERLEAVE_ITERATIONS";
pub const MAX_TIME_VAR: &str = "INTERLEAVE_MAX_TIME";
/// The `bench.sh` settings for a sequential run. They apply to an interleaved
/// run too, unless the `INTERLEAVE_*` variable is set.
const BENCH_SH_ITERATIONS_VAR: &str = "ITERATIONS";
const BENCH_SH_MAX_TIME_VAR: &str = "MAX_TIME";

const DEFAULT_ITERATIONS: u32 = 10;

/// How the runner measures the two sides of a `bench.sh` benchmark.
#[derive(Debug, Clone, PartialEq)]
pub enum BenchMode {
    Sequential,
    Interleave(InterleaveOptions),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterleaveOptions {
    pub iterations: u32,
    pub max_time: Option<f64>,
}

/// Read the mode from the trigger's shared `env:` block.
///
/// A bad value is an error rather than a silent fallback, because the person
/// who set it would otherwise misread how the numbers were measured.
pub fn bench_mode(shared_env: &HashMap<String, String>) -> Result<BenchMode> {
    let mode = shared_env
        .get(MODE_VAR)
        .map(|m| m.trim().to_ascii_lowercase());
    match mode.as_deref() {
        Some("sequential") => Ok(BenchMode::Sequential),
        None | Some("") | Some("interleave") | Some("interleaved") => {
            let iterations = match iterations(shared_env, ITERATIONS_VAR)? {
                Some(n) => n,
                None => {
                    iterations(shared_env, BENCH_SH_ITERATIONS_VAR)?.unwrap_or(DEFAULT_ITERATIONS)
                }
            };
            let max_time = match seconds(shared_env, MAX_TIME_VAR)? {
                Some(t) => Some(t),
                // `MAX_TIME` limits one side. `--max-time` limits the sum of both.
                None => seconds(shared_env, BENCH_SH_MAX_TIME_VAR)?.map(|t| t * 2.0),
            };
            Ok(BenchMode::Interleave(InterleaveOptions {
                iterations,
                max_time,
            }))
        }
        Some(other) => bail!("{MODE_VAR} must be `sequential` or `interleave`, got {other:?}"),
    }
}

/// `bench.sh` treats an empty variable as unset, so both parsers do too.
fn iterations(env: &HashMap<String, String>, var: &str) -> Result<Option<u32>> {
    match env.get(var).map(|v| v.trim()) {
        None | Some("") => Ok(None),
        Some(v) => match v.parse::<u32>() {
            Ok(n) if n >= 1 => Ok(Some(n)),
            _ => bail!("{var} must be a whole number of at least 1, got {v:?}"),
        },
    }
}

fn seconds(env: &HashMap<String, String>, var: &str) -> Result<Option<f64>> {
    match env.get(var).map(|v| v.trim()) {
        None | Some("") => Ok(None),
        Some(v) => match v.parse::<f64>() {
            Ok(t) if t > 0.0 && t.is_finite() => Ok(Some(t)),
            _ => bail!("{var} must be a number of seconds above 0, got {v:?}"),
        },
    }
}

/// The binary that `bench.sh` runs its suites with.
pub const BENCHMARK_RUNNER: &str = "benchmark_runner";

/// A benchmark that `interleave.py` can drive. It runs every query of the
/// benchmark in one baseline and one branch `benchmark_runner` process.
#[derive(Debug, Clone, PartialEq)]
pub struct Suite {
    /// `KEY=VALUE` settings that `bench.sh` sets for this suite.
    pub env: Vec<String>,
    /// The `benchmark_runner` suite name and its arguments, without `-o`.
    pub args: Vec<String>,
    /// The file name `bench.sh` gives this benchmark under `results/<side>/`.
    pub results_filename: String,
}

/// The interleavable form of `bench`, or `None` if the runner has none.
///
/// The arguments match what `bench.sh` passes for a sequential run, so both
/// modes measure the same thing. `--iterations` is left out: in lockstep mode
/// the orchestrator decides every iteration.
pub fn suite(bench: &str, bench_benchmarks: &Path) -> Option<Suite> {
    let tpch = |format, sf| ["tpch", "--format", format, "--scale-factor", sf].to_vec();
    let clickbench = |suite, partitioning| [suite, "--partitioning", partitioning].to_vec();
    let (args, results_stem) = match bench {
        "tpch" => (tpch("parquet", "1"), "tpch_sf1"),
        "tpch10" => (tpch("parquet", "10"), "tpch_sf10"),
        "tpch_mem" => (tpch("mem", "1"), "tpch_mem_sf1"),
        "tpch_mem10" => (tpch("mem", "10"), "tpch_mem_sf10"),
        "clickbench_1" => (clickbench("clickbench", "single"), bench),
        "clickbench_partitioned" | "clickbench_pushdown" => {
            (clickbench("clickbench", "partitioned"), bench)
        }
        "clickbench_extended" => (clickbench("clickbench_extended", "single"), bench),
        _ => return None,
    };
    let env: &[&str] = match bench {
        "clickbench_pushdown" => &[
            "DATAFUSION_EXECUTION_PARQUET_PUSHDOWN_FILTERS=true",
            "DATAFUSION_EXECUTION_PARQUET_REORDER_FILTERS=true",
        ],
        _ => &[],
    };
    let mut args = words(&args);
    args.extend(["--path".into(), path_arg(&bench_benchmarks.join("data"))]);
    Some(Suite {
        env: words(env),
        args,
        results_filename: format!("{results_stem}.json"),
    })
}

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|w| w.to_string()).collect()
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// One side of an interleaved run.
pub struct Side<'a> {
    /// The directory that holds the side's prebuilt binaries
    /// (`target/release`).
    pub bin_dir: &'a Path,
    pub results_file: &'a Path,
    /// The trigger's shared vars. The process inherits them from the pod.
    pub shared_env: &'a HashMap<String, String>,
    pub extra_env: &'a [String],
}

/// Check that this run can interleave. The error is the reason it cannot.
///
/// `--help` is the probe because `interleave.py` finds out that a binary
/// rejects `--lockstep-in` only after it starts the run.
pub async fn check_support(
    script: &Path,
    base_bin_dir: &Path,
    branch_bin_dir: &Path,
) -> std::result::Result<(), String> {
    if !script.exists() {
        return Err("the branch has no `benchmarks/interleave.py`".into());
    }
    for (side, dir) in [("base", base_bin_dir), ("branch", branch_bin_dir)] {
        let bin = path_arg(&dir.join(BENCHMARK_RUNNER));
        let supported = shell::run_command(&bin, &["--help"], Path::new("/"))
            .await
            .is_ok_and(|help| help.contains("--lockstep-in"));
        if !supported {
            return Err(format!(
                "the {side} `{BENCHMARK_RUNNER}` does not support `--lockstep-in`"
            ));
        }
    }
    Ok(())
}

/// The `python3 interleave.py ...` command for `suite`.
///
/// Each side's command is a string that `interleave.py` splits with `shlex`.
/// It starts with `env`, so the per-side env vars and `TMPDIR` reach only that
/// side's process.
pub fn command(
    script: &Path,
    options: &InterleaveOptions,
    suite: &Suite,
    base: &Side<'_>,
    branch: &Side<'_>,
    cwd: &Path,
    spill_dir: &Path,
) -> CommandRun {
    let mut args = vec![
        path_arg(script),
        "--iterations".into(),
        options.iterations.to_string(),
    ];
    if let Some(max_time) = options.max_time {
        args.extend(["--max-time".into(), max_time.to_string()]);
    }
    args.extend([
        "--baseline".into(),
        side_command(suite, base, spill_dir),
        "--branch".into(),
        side_command(suite, branch, spill_dir),
    ]);
    CommandRun {
        program: "python3".into(),
        args,
        cwd: cwd.into(),
        spill_dir: Some(spill_dir.into()),
    }
}

fn side_command(suite: &Suite, side: &Side<'_>, spill_dir: &Path) -> String {
    let mut words = vec!["env".to_string()];
    words.extend(side.extra_env.iter().cloned());
    // After `extra_env`, like `bench.sh`, which sets them inline for the suite.
    words.extend(suite.env.iter().cloned());
    // After `extra_env`, so a trigger cannot move the spill files away from
    // the directory the monitor samples.
    words.push(format!("TMPDIR={}", spill_dir.display()));
    words.push(path_arg(&side.bin_dir.join(BENCHMARK_RUNNER)));
    words.extend(suite.args.iter().cloned());
    words.extend(["-o".into(), path_arg(side.results_file)]);
    words.extend(bench_sh_flags(side.shared_env, side.extra_env));
    words
        .iter()
        .map(|w| shell_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The flags `bench.sh` derives from env vars that `benchmark_runner` does not
/// read itself. It does read `BENCH_QUERY` and `BENCH_SUBGROUP`.
fn bench_sh_flags(shared_env: &HashMap<String, String>, extra_env: &[String]) -> Vec<String> {
    // A per-side var overrides the shared one.
    let value = |key: &str| {
        extra_env
            .iter()
            .find_map(|a| a.split_once('=').filter(|(k, _)| *k == key))
            .map(|(_, v)| v)
            .or_else(|| shared_env.get(key).map(String::as_str))
    };
    let mut flags = Vec::new();
    if let Some(query) = value("QUERY").filter(|q| !q.is_empty()) {
        flags.extend(["--query".into(), query.into()]);
    }
    if value("SIMULATE_LATENCY") == Some("true") {
        flags.push("--simulate-latency".into());
    }
    flags
}

/// Quote `word` for Python's `shlex.split`.
fn shell_quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
    if safe {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// How one benchmark was measured.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Interleaved,
    /// The mode was interleave, but this benchmark ran sequentially.
    Sequential {
        reason: String,
    },
}

/// The result comment's line on the mode, plus a note for each benchmark that
/// could not interleave.
pub fn mode_section(mode: &BenchMode, outcomes: &[(String, Outcome)]) -> String {
    const SEQUENTIAL: &str =
        "**Mode:** sequential (all base iterations, then all branch iterations)\n\n";
    let options = match mode {
        BenchMode::Sequential => return SEQUENTIAL.into(),
        BenchMode::Interleave(options) => options,
    };
    let fallbacks: Vec<_> = outcomes
        .iter()
        .filter_map(|(bench, outcome)| match outcome {
            Outcome::Sequential { reason } => Some((bench, reason)),
            Outcome::Interleaved => None,
        })
        .collect();
    let none_interleaved = fallbacks.len() == outcomes.len();
    let mut section = if none_interleaved {
        SEQUENTIAL.to_string()
    } else {
        let mut limits = format!("at least {} pairs per query", options.iterations);
        if let Some(max_time) = options.max_time {
            limits.push_str(&format!(", up to {max_time}s per query"));
        }
        format!(
            "**Mode:** interleaved (`interleave.py`: one base and one branch process \
             per benchmark alternate single iterations ABBA, {limits})\n\n"
        )
    };
    if !fallbacks.is_empty() {
        section.push_str(if none_interleaved {
            "Interleaving was not possible:\n\n"
        } else {
            "These benchmarks ran **sequentially** instead:\n\n"
        });
        for (bench, reason) in fallbacks {
            section.push_str(&format!("- `{bench}`: {reason}\n"));
        }
        section.push('\n');
    }
    section
}

/// The shared spill directory of an interleaved run. Both processes of a
/// query run at the same time, so the monitor cannot split their spill.
pub fn spill_dir(bench: &str) -> PathBuf {
    PathBuf::from(format!("/workspace/spill-interleave-{bench}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn mode_sequential_is_opt_in() {
        assert_eq!(
            bench_mode(&env(&[(MODE_VAR, "sequential")])).unwrap(),
            BenchMode::Sequential
        );
    }

    #[test]
    fn mode_interleave_with_defaults_and_overrides() {
        for vars in [
            &[][..],
            &[(MODE_VAR, "interleave")],
            &[("ITERATIONS", ""), ("MAX_TIME", "")],
        ] {
            assert_eq!(
                bench_mode(&env(vars)).unwrap(),
                BenchMode::Interleave(InterleaveOptions {
                    iterations: 10,
                    max_time: None
                })
            );
        }
        assert_eq!(
            bench_mode(&env(&[
                (MODE_VAR, "Interleave"),
                (ITERATIONS_VAR, "4"),
                (MAX_TIME_VAR, "30"),
            ]))
            .unwrap(),
            BenchMode::Interleave(InterleaveOptions {
                iterations: 4,
                max_time: Some(30.0)
            })
        );
    }

    #[test]
    fn bench_sh_limits_apply_unless_overridden() {
        let bench_sh = [("ITERATIONS", "4"), ("MAX_TIME", "15")];
        assert_eq!(
            bench_mode(&env(&bench_sh)).unwrap(),
            BenchMode::Interleave(InterleaveOptions {
                iterations: 4,
                max_time: Some(30.0)
            })
        );
        let overrides = [(ITERATIONS_VAR, "6"), (MAX_TIME_VAR, "20")];
        assert_eq!(
            bench_mode(&env(&[bench_sh, overrides].concat())).unwrap(),
            BenchMode::Interleave(InterleaveOptions {
                iterations: 6,
                max_time: Some(20.0)
            })
        );
    }

    #[test]
    fn bench_sh_flags_read_shared_and_per_side_vars() {
        let flags = |shared: &[(&str, &str)], side: &[&str]| {
            bench_sh_flags(&env(shared), &words(side)).join(" ")
        };
        assert_eq!(flags(&[("SIMULATE_LATENCY", "false")], &["A=b"]), "");
        let shared = [("QUERY", "3"), ("SIMULATE_LATENCY", "true")];
        assert_eq!(flags(&shared, &[]), "--query 3 --simulate-latency");
        assert_eq!(flags(&shared, &["QUERY=7"]), "--query 7 --simulate-latency");
    }

    #[test]
    fn mode_rejects_bad_values() {
        assert!(bench_mode(&env(&[(MODE_VAR, "abba")])).is_err());
        for bad in ["0", "-1", "ten"] {
            assert!(bench_mode(&env(&[(MODE_VAR, "interleave"), (ITERATIONS_VAR, bad)])).is_err());
        }
        for bad in ["0", "-5", "inf", "soon"] {
            assert!(bench_mode(&env(&[(MODE_VAR, "interleave"), (MAX_TIME_VAR, bad)])).is_err());
        }
    }

    fn suite_or_panic(bench: &str) -> Suite {
        suite(bench, Path::new("/b")).unwrap()
    }

    #[test]
    fn tpch_suites_match_bench_sh() {
        for (bench, args, results_filename) in [
            (
                "tpch10",
                "tpch --format parquet --scale-factor 10 --path /b/data",
                "tpch_sf10.json",
            ),
            (
                "tpch_mem",
                "tpch --format mem --scale-factor 1 --path /b/data",
                "tpch_mem_sf1.json",
            ),
        ] {
            let s = suite_or_panic(bench);
            assert_eq!(s.args.join(" "), args);
            assert!(s.env.is_empty());
            assert_eq!(s.results_filename, results_filename);
        }
    }

    #[test]
    fn clickbench_suites_match_bench_sh() {
        for (bench, args) in [
            (
                "clickbench_1",
                "clickbench --partitioning single --path /b/data",
            ),
            (
                "clickbench_partitioned",
                "clickbench --partitioning partitioned --path /b/data",
            ),
            (
                "clickbench_pushdown",
                "clickbench --partitioning partitioned --path /b/data",
            ),
            (
                "clickbench_extended",
                "clickbench_extended --partitioning single --path /b/data",
            ),
        ] {
            let s = suite_or_panic(bench);
            assert_eq!(s.args.join(" "), args);
            assert_eq!(s.results_filename, format!("{bench}.json"));
        }

        assert!(suite_or_panic("clickbench_partitioned").env.is_empty());
        assert_eq!(
            suite_or_panic("clickbench_pushdown").env,
            [
                "DATAFUSION_EXECUTION_PARQUET_PUSHDOWN_FILTERS=true",
                "DATAFUSION_EXECUTION_PARQUET_REORDER_FILTERS=true"
            ]
        );
    }

    #[test]
    fn other_benchmarks_have_no_interleaved_form() {
        assert_eq!(suite("tpcds", Path::new("/b")), None);
        assert_eq!(suite("sort_pushdown", Path::new("/b")), None);
    }

    /// Write an executable `benchmark_runner` in `dir` whose output is `help`.
    fn fake_runner(dir: &Path, help: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(BENCHMARK_RUNNER);
        std::fs::write(&path, format!("#!/bin/sh\necho '{help}'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn check_support_needs_the_script_and_lockstep_on_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("interleave.py");
        let base = dir.path().join("base");
        let branch = dir.path().join("branch");
        fake_runner(&base, "--iterations <N>");
        fake_runner(&branch, "--lockstep-in <FILE>");

        assert_eq!(
            check_support(&script, &base, &branch).await,
            Err("the branch has no `benchmarks/interleave.py`".into())
        );

        std::fs::write(&script, "").unwrap();
        assert_eq!(
            check_support(&script, &base, &branch).await,
            Err("the base `benchmark_runner` does not support `--lockstep-in`".into())
        );
        assert_eq!(
            check_support(&script, &branch, &base).await,
            Err("the branch `benchmark_runner` does not support `--lockstep-in`".into())
        );
        assert_eq!(check_support(&script, &branch, &branch).await, Ok(()));
    }

    #[test]
    fn command_passes_each_side_its_env_and_output() {
        let suite = Suite {
            env: vec!["SUITE_SETTING=on".into()],
            args: words(&["tpch", "--path", "/b/data"]),
            results_filename: "tpch_sf1.json".into(),
        };
        let shared_env = env(&[("SIMULATE_LATENCY", "true")]);
        let base_env = vec!["DATAFUSION_RUNTIME_MEMORY_LIMIT=1G".to_string()];
        let branch_env = vec!["RUST_LOG=a b".to_string(), "QUERY=3".to_string()];
        let base = Side {
            bin_dir: Path::new("/base/target/release"),
            results_file: Path::new("/b/results/HEAD/tpch_sf1.json"),
            shared_env: &shared_env,
            extra_env: &base_env,
        };
        let branch = Side {
            bin_dir: Path::new("/br/target/release"),
            results_file: Path::new("/b/results/my-branch/tpch_sf1.json"),
            shared_env: &shared_env,
            extra_env: &branch_env,
        };
        let options = InterleaveOptions {
            iterations: 6,
            max_time: Some(30.0),
        };
        let script = Path::new("/br/benchmarks/interleave.py");
        let run = command(
            script,
            &options,
            &suite,
            &base,
            &branch,
            Path::new("/b"),
            Path::new("/spill"),
        );

        assert_eq!(run.program, "python3");
        assert_eq!(
            run.args,
            [
                "/br/benchmarks/interleave.py",
                "--iterations",
                "6",
                "--max-time",
                "30",
                "--baseline",
                "env DATAFUSION_RUNTIME_MEMORY_LIMIT=1G SUITE_SETTING=on TMPDIR=/spill \
                 /base/target/release/benchmark_runner tpch --path /b/data \
                 -o /b/results/HEAD/tpch_sf1.json --simulate-latency",
                "--branch",
                "env 'RUST_LOG=a b' QUERY=3 SUITE_SETTING=on TMPDIR=/spill \
                 /br/target/release/benchmark_runner tpch --path /b/data \
                 -o /b/results/my-branch/tpch_sf1.json --query 3 --simulate-latency",
            ]
        );
        assert_eq!(run.cwd, Path::new("/b"));
        assert_eq!(run.spill_dir.as_deref(), Some(Path::new("/spill")));
    }

    #[test]
    fn shell_quote_round_trips_awkward_words() {
        assert_eq!(shell_quote("plain/path-1.json"), "plain/path-1.json");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn mode_section_states_the_mode_and_each_fallback() {
        assert!(mode_section(&BenchMode::Sequential, &[]).starts_with("**Mode:** sequential"));

        let mode = BenchMode::Interleave(InterleaveOptions {
            iterations: 10,
            max_time: Some(60.0),
        });
        let all_ok = mode_section(&mode, &[("tpch".into(), Outcome::Interleaved)]);
        assert!(all_ok.starts_with("**Mode:** interleaved"));
        assert!(all_ok.contains("at least 10 pairs per query, up to 60s per query"));
        assert!(!all_ok.contains("sequentially"));

        let mixed = mode_section(
            &mode,
            &[
                ("tpch".into(), Outcome::Interleaved),
                (
                    "tpcds".into(),
                    Outcome::Sequential {
                        reason: "the runner has no interleaved form of it".into(),
                    },
                ),
            ],
        );
        assert!(mixed.contains(
            "ran **sequentially** instead:\n\n- `tpcds`: the runner has no interleaved form of it\n"
        ));
        assert!(!mixed.contains("`tpch`"));

        let none = mode_section(
            &mode,
            &[(
                "sql".into(),
                Outcome::Sequential {
                    reason: "no".into(),
                },
            )],
        );
        assert!(none.starts_with("**Mode:** sequential"));
        assert!(none.ends_with("Interleaving was not possible:\n\n- `sql`: no\n\n"));
    }
}
