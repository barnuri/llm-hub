//! CPU name, GPU name and free disk of this machine, on macOS, Linux and Windows.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use crate::services::local_recommend::machine::Machine;

/// What does not change while the hub runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Hardware {
    pub machine: Machine,
    pub cpu_name: Option<String>,
    pub gpu_name: Option<String>,
}

/// Runs a program and returns its standard output, or `None` when it fails.
type Run<'a> = &'a dyn Fn(&str, &[&str]) -> Option<String>;

impl Hardware {
    /// Detects the hardware once per process. It spawns programs, so call it off the runtime
    /// threads.
    ///
    /// # Errors
    /// Returns a message when the RAM size is not detectable. It does not cache a failure.
    pub fn cached() -> Result<&'static Hardware, String> {
        static HARDWARE: OnceLock<Hardware> = OnceLock::new();
        if let Some(hardware) = HARDWARE.get() {
            return Ok(hardware);
        }
        let machine = Machine::detect(None, None, None, None)?;
        Ok(HARDWARE.get_or_init(|| {
            let cpu_name = cpu_name(&run_program);
            let gpu_name = gpu_name(machine.unified, cpu_name.as_deref(), &run_program);
            Hardware {
                machine,
                cpu_name,
                gpu_name,
            }
        }))
    }
}

fn run_program(program: &str, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window may flash when the hub runs as a service.
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let output = command.output().ok().filter(|out| out.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn powershell(run: Run<'_>, script: &str) -> Option<String> {
    run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", script],
    )
}

fn cpu_name(run: Run<'_>) -> Option<String> {
    if cfg!(target_os = "macos") {
        first_line(&run("sysctl", &["-n", "machdep.cpu.brand_string"])?)
    } else if cfg!(windows) {
        first_line(&powershell(run, "(Get-CimInstance Win32_Processor).Name")?)
    } else {
        parse_cpuinfo(&std::fs::read_to_string("/proc/cpuinfo").ok()?)
    }
}

fn gpu_name(unified: bool, cpu_name: Option<&str>, run: Run<'_>) -> Option<String> {
    // The Apple silicon GPU is part of the chip, so it carries the chip's name.
    if unified {
        return cpu_name.map(str::to_owned);
    }
    if cfg!(windows) {
        let script = "(Get-CimInstance Win32_VideoController).Name";
        return join_lines(&powershell(run, script)?);
    }
    if cfg!(target_os = "macos") {
        return parse_system_profiler(&run("system_profiler", &["SPDisplaysDataType"])?);
    }
    run("nvidia-smi", &["--query-gpu=name", "--format=csv,noheader"])
        .and_then(|text| join_lines(&text))
        .or_else(|| parse_lspci(&run("lspci", &[])?))
}

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Joins the names of several GPUs with `, `.
fn join_lines(text: &str) -> Option<String> {
    let names: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// Reads `model name` of `/proc/cpuinfo`, or `Model` on ARM boards that have no model name.
fn parse_cpuinfo(cpuinfo: &str) -> Option<String> {
    ["model name", "Model"].iter().find_map(|key| {
        cpuinfo.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            let value = value.trim();
            (name.trim() == *key && !value.is_empty()).then(|| value.to_owned())
        })
    })
}

fn parse_system_profiler(text: &str) -> Option<String> {
    let names: Vec<&str> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Chipset Model:"))
        .map(str::trim)
        .collect();
    join_lines(&names.join("\n"))
}

fn parse_lspci(text: &str) -> Option<String> {
    const CLASSES: [&str; 3] = [
        "VGA compatible controller: ",
        "3D controller: ",
        "Display controller: ",
    ];
    let names: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            CLASSES
                .iter()
                .find_map(|class| line.split_once(class).map(|(_, name)| name))
        })
        .collect();
    join_lines(&names.join("\n"))
}

/// Free bytes this user can write on the filesystem of `path`. A missing folder counts as its
/// nearest existing parent. `None` when the OS does not report it.
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    filesystem_free_bytes(existing)
}

#[cfg(unix)]
#[allow(
    clippy::useless_conversion,
    reason = "the statvfs field types differ between macOS and Linux"
)]
fn filesystem_free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stats` points to writable memory of a statvfs.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so it filled `stats`.
    let stats = unsafe { stats.assume_init() };
    Some(u64::from(stats.f_bavail).saturating_mul(u64::from(stats.f_frsize)))
}

#[cfg(windows)]
fn filesystem_free_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0_u64;
    // SAFETY: `wide` is NUL-terminated, `free` is writable, and the other outputs may be null.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &raw mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(not(any(unix, windows)))]
fn filesystem_free_bytes(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpuinfo_prefers_the_model_name_then_the_board_model() {
        let x86 = "processor\t: 0\nmodel\t\t: 85\nmodel name\t: Xeon 8259CL\n";
        assert_eq!(parse_cpuinfo(x86).as_deref(), Some("Xeon 8259CL"));
        let arm = "processor\t: 0\nModel\t\t: Raspberry Pi 5\n";
        assert_eq!(parse_cpuinfo(arm).as_deref(), Some("Raspberry Pi 5"));
        assert_eq!(parse_cpuinfo("processor: 0\nmodel name:\n"), None);
    }

    #[test]
    fn system_profiler_lists_every_chipset() {
        let text = "  Intel:\n    Chipset Model: Iris Pro\n  AMD:\n    Chipset Model: R9 M370X\n";
        assert_eq!(
            parse_system_profiler(text).as_deref(),
            Some("Iris Pro, R9 M370X")
        );
        assert_eq!(parse_system_profiler("Graphics/Displays:\n"), None);
    }

    #[test]
    fn lspci_keeps_only_display_devices() {
        let text = "00:02.0 VGA compatible controller: Intel UHD\n\
                    00:1f.3 Audio device: Intel\n\
                    01:00.0 3D controller: NVIDIA RTX 3060\n";
        assert_eq!(
            parse_lspci(text).as_deref(),
            Some("Intel UHD, NVIDIA RTX 3060")
        );
        assert_eq!(parse_lspci("00:1f.3 Audio device: Intel\n"), None);
    }

    #[test]
    fn line_helpers_skip_blank_lines() {
        assert_eq!(first_line("\n  Apple M3 \n").as_deref(), Some("Apple M3"));
        assert_eq!(first_line("\n"), None);
        assert_eq!(join_lines("A\r\n\r\nB\r\n").as_deref(), Some("A, B"));
        assert_eq!(join_lines(" \n"), None);
    }

    #[test]
    fn unified_memory_names_the_gpu_after_the_chip() {
        let name = gpu_name(true, Some("Apple M3 Max"), &|_, _| None);
        assert_eq!(name.as_deref(), Some("Apple M3 Max"));
    }

    #[test]
    fn missing_tools_leave_the_names_unknown() {
        assert_eq!(gpu_name(false, None, &|_, _| None), None);
    }

    #[test]
    fn a_tool_that_answers_gives_the_gpu_name() {
        let run = |program: &str, _: &[&str]| {
            Some(match program {
                "system_profiler" => "Chipset Model: Test GPU\n".to_owned(),
                _ => "Test GPU\n".to_owned(),
            })
        };
        assert_eq!(gpu_name(false, None, &run).as_deref(), Some("Test GPU"));
    }

    #[test]
    fn run_program_is_none_for_a_missing_program() {
        assert_eq!(run_program("llm-hub-no-such-program", &[]), None);
    }

    #[test]
    fn free_disk_of_a_missing_folder_uses_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_disk_bytes(dir.path()).unwrap() > 0);
        assert!(free_disk_bytes(&dir.path().join("a").join("b")).unwrap() > 0);
    }
}
