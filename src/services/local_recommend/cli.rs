use std::fmt::Write as _;
use std::path::PathBuf;

use super::machine::Machine;
use super::{Bandwidth, LocalRecommend, Recommendation, Suggestions};

const DEFAULT_LIMIT: usize = 10;

#[derive(Debug, Default, PartialEq)]
struct Options {
    ram_gb: Option<f64>,
    vram_gb: Option<f64>,
    disk_gb: Option<f64>,
    cpus: Option<usize>,
    limit: Option<usize>,
    all: bool,
    json: bool,
    dry_run: bool,
    keep_list: Option<PathBuf>,
}

/// Runs `llm-hub local recommend`. Nothing is downloaded: it lists, ranks and plans.
///
/// # Errors
/// Returns a message when an argument is invalid or the keep list cannot be written.
pub fn run(args: &[String]) -> Result<(), String> {
    let options = parse(args)?;
    let machine = Machine::detect(
        options.ram_gb,
        options.vram_gb,
        options.disk_gb,
        options.cpus,
    )?;
    let output = render(&options, &machine)?;
    print!("{output}");
    if let Some(path) = &options.keep_list {
        append_keep_list(path, &selected(&options, &machine))?;
    }
    Ok(())
}

fn suggestions(options: &Options, machine: &Machine) -> Suggestions {
    LocalRecommend::suggest(
        machine,
        Bandwidth::default(),
        options.limit.unwrap_or(DEFAULT_LIMIT),
        options.all,
    )
}

/// Both lists as one, coding agents first, each model once.
fn selected(options: &Options, machine: &Machine) -> Vec<Recommendation> {
    let lists = suggestions(options, machine);
    let mut rows = lists.coding_agent;
    for row in lists.models {
        if rows.iter().all(|seen| seen.key != row.key) {
            rows.push(row);
        }
    }
    rows
}

fn table(out: &mut String, rows: &[Recommendation], score: fn(&Recommendation) -> Option<f64>) {
    let _ = writeln!(
        out,
        "{:<38} {:<8} {:>7} {:>6} {:<6} {:>6} {:<8} good for",
        "model", "quant", "size_gb", "score", "where", "tok/s", "speed"
    );
    for row in rows {
        let _ = writeln!(
            out,
            "{:<38} {:<8} {:>7.1} {:>6.1} {:<6} {:>6.1} {:<8} {}",
            row.key,
            row.quant,
            row.size_gb,
            score(row).unwrap_or_default(),
            format!("{:?}", row.placement).to_lowercase(),
            row.tokens_per_second,
            row.speed.label(),
            row.good_for
        );
    }
}

fn render(options: &Options, machine: &Machine) -> Result<String, String> {
    let lists = suggestions(options, machine);
    if options.json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "machine": {
                "ram_gb": machine.ram_gb,
                "vram_gb": machine.vram_gb,
                "unified": machine.unified,
                "disk_gb": machine.disk_gb,
                "cpus": machine.cpus,
            },
            "coding_agent": lists.coding_agent,
            "coding_agent_note": lists.coding_agent_note,
            "models": lists.models,
        }))
        .map(|text| text + "\n")
        .map_err(|error| error.to_string());
    }
    let mut out = format!(
        "machine: {:.0} GB RAM, {:.0} GB VRAM{}, {} CPUs\n",
        machine.ram_gb,
        machine.vram_gb,
        if machine.unified { " (unified)" } else { "" },
        machine.cpus
    );
    out.push_str("\ncoding agent (ranked by LMArena coding score):\n");
    match &lists.coding_agent_note {
        Some(note) => {
            let _ = writeln!(out, "{note}");
        }
        None => table(&mut out, &lists.coding_agent, |row| row.agent_quality),
    }
    out.push_str("\nchat and simple tasks (ranked by chat score):\n");
    if lists.models.is_empty() {
        out.push_str("no model fits this machine\n");
    } else {
        table(&mut out, &lists.models, |row| row.chat_quality);
    }
    let rows = selected(options, machine);
    if options.dry_run && !rows.is_empty() {
        out.push_str("\ndry run plan (nothing is downloaded):\n");
        let mut total = 0.0;
        for row in &rows {
            total += row.size_gb;
            let _ = writeln!(
                out,
                "  pull {} {} ({:.1} GB)",
                row.key, row.quant, row.size_gb
            );
        }
        let _ = writeln!(out, "  total download: {total:.1} GB");
    }
    Ok(out)
}

fn append_keep_list(path: &std::path::Path, rows: &[Recommendation]) -> Result<(), String> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    for row in rows {
        writeln!(file, "local/{}-{}", row.key, row.quant.to_ascii_lowercase())
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    }
    Ok(())
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        let name = args[index].as_str();
        match name {
            "--all" => options.all = true,
            "--json" => options.json = true,
            "--dry-run" => options.dry_run = true,
            "--ram-gb" => options.ram_gb = Some(number(args, &mut index, name)?),
            "--vram-gb" => options.vram_gb = Some(number(args, &mut index, name)?),
            "--disk-gb" => options.disk_gb = Some(number(args, &mut index, name)?),
            "--cpus" => options.cpus = Some(count(args, &mut index, name)?),
            "--limit" => options.limit = Some(count(args, &mut index, name)?),
            "--keep-list" => {
                options.keep_list = Some(PathBuf::from(text(args, &mut index, name)?));
            }
            unknown => return Err(format!("unknown argument: {unknown}")),
        }
        index += 1;
    }
    Ok(options)
}

fn text<'a>(args: &'a [String], index: &mut usize, name: &str) -> Result<&'a str, String> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("{name} requires a value"))
}

fn number(args: &[String], index: &mut usize, name: &str) -> Result<f64, String> {
    let value = text(args, index, name)?;
    value
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| format!("{name} needs a non-negative number, got {value}"))
}

fn count(args: &[String], index: &mut usize, name: &str) -> Result<usize, String> {
    let value = text(args, index, name)?;
    value
        .parse::<usize>()
        .map_err(|_| format!("{name} needs a whole number, got {value}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn pc() -> Machine {
        Machine {
            ram_gb: 32.0,
            vram_gb: 8.0,
            unified: false,
            disk_gb: Some(70.0),
            cpus: 12,
        }
    }

    #[test]
    fn parse_reads_every_option() {
        let options = parse(&args(&[
            "--ram-gb",
            "32",
            "--vram-gb",
            "8",
            "--disk-gb",
            "70",
            "--cpus",
            "12",
            "--limit",
            "5",
            "--all",
            "--json",
            "--dry-run",
            "--keep-list",
            "k.txt",
        ]))
        .unwrap();
        assert_eq!(options.ram_gb, Some(32.0));
        assert_eq!(options.cpus, Some(12));
        assert_eq!(options.limit, Some(5));
        assert!(options.all && options.json && options.dry_run);
        assert_eq!(options.keep_list, Some(PathBuf::from("k.txt")));
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(parse(&args(&["--nope"])).unwrap_err().contains("unknown"));
        assert!(
            parse(&args(&["--ram-gb"]))
                .unwrap_err()
                .contains("requires")
        );
        assert!(
            parse(&args(&["--ram-gb", "x"]))
                .unwrap_err()
                .contains("number")
        );
        assert!(
            parse(&args(&["--ram-gb", "-1"]))
                .unwrap_err()
                .contains("number")
        );
        assert!(
            parse(&args(&["--limit", "1.5"]))
                .unwrap_err()
                .contains("whole")
        );
    }

    #[test]
    fn table_lists_the_machine_and_models() {
        let text = render(&Options::default(), &pc()).unwrap();
        assert!(text.starts_with("machine: 32 GB RAM, 8 GB VRAM, 12 CPUs"));
        assert!(text.contains("quant"));
        assert!(!text.contains("dry run"));
    }

    #[test]
    fn dry_run_prints_a_plan() {
        let options = Options {
            dry_run: true,
            limit: Some(2),
            ..Options::default()
        };
        let text = render(&options, &pc()).unwrap();
        assert!(text.contains("dry run plan"));
        assert!(text.contains("total download"));
    }

    #[test]
    fn json_output_parses() {
        let options = Options {
            json: true,
            limit: Some(3),
            ..Options::default()
        };
        let value: serde_json::Value =
            serde_json::from_str(&render(&options, &pc()).unwrap()).unwrap();
        assert_eq!(value["machine"]["cpus"], 12);
        assert!(value["models"].as_array().unwrap().len() <= 3);
        assert!(value["coding_agent"].as_array().unwrap().len() <= 3);
    }

    #[test]
    fn unified_machine_is_labelled_and_empty_machine_says_so() {
        let mac = Machine {
            unified: true,
            ..pc()
        };
        assert!(
            render(&Options::default(), &mac)
                .unwrap()
                .contains("(unified)")
        );
        let none = Machine {
            ram_gb: 4.0,
            vram_gb: 0.0,
            disk_gb: Some(1.0),
            ..pc()
        };
        let text = render(&Options::default(), &none).unwrap();
        assert!(text.contains("no model fits"));
        assert!(text.contains("No model fits this machine as a coding agent"));
    }

    #[test]
    fn keep_list_appends_local_ids() {
        let dir = std::env::temp_dir().join(format!("llm-hub-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keep.txt");
        let options = Options {
            limit: Some(2),
            ..Options::default()
        };
        append_keep_list(&path, &selected(&options, &pc())).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written.lines().count(), selected(&options, &pc()).len());
        assert!(written.lines().all(|line| line.starts_with("local/")));
        assert!(append_keep_list(&dir, &[]).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_with_explicit_machine_succeeds() {
        run(&args(&[
            "--ram-gb",
            "32",
            "--vram-gb",
            "8",
            "--cpus",
            "4",
            "--limit",
            "1",
        ]))
        .unwrap();
        assert!(run(&args(&["--bad"])).is_err());
    }
}
