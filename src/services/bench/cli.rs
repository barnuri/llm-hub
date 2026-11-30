use std::path::PathBuf;
use std::time::Duration;

use super::BenchSuite;
use super::limits::Limits;
use super::runner::RunOptions;
use crate::services::launch::harness::Harness;

const DEFAULT_OUT_DIR: &str = "bench-results";

/// Runs `llm-hub local bench` with explicit arguments.
///
/// # Errors
/// Returns a message when the arguments or benchmark run are invalid.
pub async fn run(args: Vec<String>) -> Result<(), String> {
    let options = parse(&args)?;
    super::runner::run(options).await
}

fn parse(args: &[String]) -> Result<RunOptions, String> {
    let mut keep_list = None;
    let mut suites = Vec::new();
    let mut model = None;
    let mut harnesses = Vec::new();
    let mut out_dir = PathBuf::from(DEFAULT_OUT_DIR);
    let mut timeout = Limits::default().request_timeout;
    let mut resume = false;
    let mut index = 0;

    while index < args.len() {
        let option = args[index].as_str();
        match option {
            "--keep-list" => keep_list = Some(PathBuf::from(value(args, &mut index, option)?)),
            "--suite" => suites.extend(parse_suites(value(args, &mut index, option)?)?),
            "--model" => model = Some(value(args, &mut index, option)?.to_owned()),
            "--harness" => harnesses.extend(parse_harnesses(value(args, &mut index, option)?)?),
            "--out" => out_dir = PathBuf::from(value(args, &mut index, option)?),
            "--timeout" => timeout = parse_timeout(value(args, &mut index, option)?)?,
            "--resume" => resume = true,
            unknown => return Err(format!("unknown argument: {unknown}")),
        }
        index += 1;
    }

    let keep_list = keep_list.ok_or_else(|| "--keep-list is required".to_owned())?;
    if model.as_deref().is_some_and(|id| !id.starts_with("local/")) {
        return Err("--model must name a local model".to_owned());
    }
    if suites.is_empty() {
        suites = all_suites();
    } else {
        deduplicate(&mut suites);
    }
    if harnesses.is_empty() {
        harnesses = all_harnesses();
    } else {
        deduplicate(&mut harnesses);
    }

    let defaults = Limits::default();
    Ok(RunOptions {
        keep_list,
        suites,
        model,
        harnesses,
        out_dir,
        limits: Limits::clamp(Limits {
            request_timeout: timeout,
            harness_timeout: defaults.harness_timeout,
            concurrency: defaults.concurrency,
            retry_backoff: defaults.retry_backoff,
        }),
        resume,
    })
}

fn value<'a>(args: &'a [String], index: &mut usize, option: &str) -> Result<&'a str, String> {
    let next = *index + 1;
    let Some(value) = args.get(next) else {
        return Err(format!("{option} requires a value"));
    };
    *index = next;
    Ok(value)
}

fn parse_suites(value: &str) -> Result<Vec<BenchSuite>, String> {
    value
        .split(',')
        .map(|name| match name {
            "speed" => Ok(BenchSuite::Speed),
            "checks" => Ok(BenchSuite::Checks),
            "generic" => Ok(BenchSuite::Generic),
            "harness" => Ok(BenchSuite::Harness),
            _ => Err(format!("unknown suite: {name}")),
        })
        .collect()
}

fn parse_harnesses(value: &str) -> Result<Vec<Harness>, String> {
    value
        .split(',')
        .map(|name| Harness::from_command(name).ok_or_else(|| format!("unknown harness: {name}")))
        .collect()
}

fn parse_timeout(value: &str) -> Result<Duration, String> {
    let seconds = value
        .parse::<u64>()
        .map_err(|_| format!("invalid timeout: {value}"))?;
    if seconds == 0 {
        return Err("timeout must be greater than zero".to_owned());
    }
    Ok(Duration::from_secs(seconds))
}

fn all_suites() -> Vec<BenchSuite> {
    vec![
        BenchSuite::Speed,
        BenchSuite::Checks,
        BenchSuite::Generic,
        BenchSuite::Harness,
    ]
}

fn all_harnesses() -> Vec<Harness> {
    vec![
        Harness::Claude,
        Harness::Codex,
        Harness::Opencode,
        Harness::CopilotCli,
        Harness::Pi,
    ]
}

fn deduplicate<T: Copy + PartialEq>(values: &mut Vec<T>) {
    let mut unique = Vec::with_capacity(values.len());
    for value in values.iter().copied() {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    *values = unique;
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::{parse, parse_timeout};
    use crate::services::bench::BenchSuite;

    #[test]
    fn parse_requires_keep_list() {
        assert_eq!(parse(&[]).unwrap_err(), "--keep-list is required");
    }

    #[test]
    fn parse_defaults_all_suites_and_harnesses() {
        let options = parse(&[String::from("--keep-list"), String::from("models.txt")]).unwrap();

        assert_eq!(options.suites.len(), 4);
        assert_eq!(options.harnesses.len(), 5);
        assert_eq!(options.out_dir, PathBuf::from("bench-results"));
    }

    #[test]
    fn parse_accepts_lists_filters_resume_and_lower_limits() {
        let options = parse(&[
            "--keep-list".into(),
            "models.json".into(),
            "--suite".into(),
            "checks,generic,checks".into(),
            "--model".into(),
            "local/m".into(),
            "--harness".into(),
            "codex,pi,codex".into(),
            "--out".into(),
            "output".into(),
            "--timeout".into(),
            "12".into(),
            "--resume".into(),
        ])
        .unwrap();

        assert_eq!(options.suites, [BenchSuite::Checks, BenchSuite::Generic]);
        assert_eq!(options.model.as_deref(), Some("local/m"));
        assert_eq!(options.harnesses.len(), 2);
        assert_eq!(options.limits.request_timeout, Duration::from_secs(12));
        assert!(options.resume);
    }

    #[test]
    fn parse_rejects_invalid_values_and_missing_arguments() {
        assert!(parse(&["--suite".into(), "invalid".into()]).is_err());
        assert!(parse(&["--harness".into(), "unknown".into()]).is_err());
        assert!(parse(&["--model".into(), "remote/m".into()]).is_err());
        assert_eq!(
            parse(&["--keep-list".into()]).unwrap_err(),
            "--keep-list requires a value"
        );
        assert_eq!(
            parse_timeout("0").unwrap_err(),
            "timeout must be greater than zero"
        );
    }

    #[test]
    fn timeout_above_the_cap_is_clamped() {
        let options = parse(&[
            "--keep-list".into(),
            "models.txt".into(),
            "--timeout".into(),
            "999".into(),
        ])
        .unwrap();

        assert_eq!(options.limits.request_timeout, Duration::from_mins(5));
        assert_eq!(options.limits.harness_timeout, Duration::from_mins(15));
    }
}
