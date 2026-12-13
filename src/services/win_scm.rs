//! The Windows service backend: registers the hub with the Service Control Manager and runs the
//! supervisor the SCM starts. The pure parts live in `win_service`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{Error, define_windows_service, service_dispatcher};

use crate::consts::{LOGS_DIR, SERVICE_BIND, SERVICE_NAME, SERVICE_PORT};
use crate::services::win_service::{
    self as plan_mod, AdminOptions, CHILD_RESTART_DELAY, DESCRIPTION, FAILURE_DELAYS,
    FAILURE_RESET, InstallOptions, InstallStep, RunArgs, ServicePlan, Supervised,
};

use super::service_manager::run;

const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WAIT_LIMIT: Duration = Duration::from_secs(30);
const PASSWORD_ENV: &str = "LLM_HUB_SERVICE_PASSWORD";

fn error_text(error: &Error) -> String {
    match std::error::Error::source(error) {
        Some(source) => format!("{error}: {source}"),
        None => error.to_string(),
    }
}

fn os_code(error: &Error) -> Option<i32> {
    match error {
        Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    }
}

fn connect(access: ServiceManagerAccess) -> Result<ServiceManager, Error> {
    ServiceManager::local_computer(None::<&str>, access)
}

fn open(manager: &ServiceManager, access: ServiceAccess) -> Result<Option<Service>, String> {
    match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => Ok(Some(service)),
        Err(e) if os_code(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(e) => Err(format!(
            "cannot open the {SERVICE_NAME} service: {}",
            error_text(&e)
        )),
    }
}

fn open_query() -> Result<Option<Service>, String> {
    let manager = connect(ServiceManagerAccess::CONNECT)
        .map_err(|e| format!("cannot reach the service manager: {}", error_text(&e)))?;
    open(
        &manager,
        ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG,
    )
}

/// Fails with a clear message when the caller is not an administrator. With `elevate` it runs
/// this command again through UAC instead and returns `Ok(true)` once that process has finished.
fn require_admin(elevate: bool) -> Result<bool, String> {
    match connect(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE) {
        Ok(_) => Ok(false),
        Err(e) if os_code(&e) == Some(ERROR_ACCESS_DENIED) => {
            if !elevate {
                return Err(
                    "this needs administrator rights: run it from an elevated PowerShell, or add --elevate"
                        .to_string(),
                );
            }
            relaunch_elevated()?;
            Ok(true)
        }
        Err(e) => Err(format!(
            "cannot reach the service manager: {}",
            error_text(&e)
        )),
    }
}

fn relaunch_elevated() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let original: Vec<String> = std::env::args().skip(1).collect();
    let (program, args) = plan_mod::elevate_command(
        &exe.display().to_string(),
        &plan_mod::without_elevate(&original),
    );
    println!("not an administrator: asking Windows for elevation (UAC)");
    let status = std::process::Command::new(&program)
        .args(&args)
        .status()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("the elevated command failed ({status})"))
    }
}

/// The result of an admin gate: the caller stops when the work is already done or only printed.
pub fn admin_gate(opts: &AdminOptions, what: &str) -> Result<bool, String> {
    if opts.dry_run {
        println!("dry run: would {what} the {SERVICE_NAME} service; nothing changed");
        return Ok(true);
    }
    require_admin(opts.elevate)
}

fn current_account(system: bool) -> Result<Option<String>, String> {
    let user = std::env::var("USERNAME").map_err(|_| "USERNAME is not set")?;
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    Ok(plan_mod::service_account(system, &user, &domain, &computer))
}

fn build_plan(exe: &Path, cwd: &Path, opts: &InstallOptions) -> Result<ServicePlan, String> {
    let profile = if opts.system {
        let home = std::env::var_os("USERPROFILE").ok_or("USERPROFILE is not set")?;
        Some(PathBuf::from(home))
    } else {
        None
    };
    Ok(plan_mod::plan(
        exe,
        cwd,
        current_account(opts.system)?,
        profile,
    ))
}

/// `service install --dry-run`: prints the plan and the steps without changing anything.
pub fn dry_run(exe: &Path, cwd: &Path, opts: &InstallOptions) -> Result<(), String> {
    let plan = build_plan(exe, cwd, opts)?;
    let (exists, running) = match open_query()? {
        Some(service) => (
            true,
            service
                .query_status()
                .is_ok_and(|s| s.current_state == ServiceState::Running),
        ),
        None => (false, false),
    };
    println!("dry run: nothing changes\n{}", plan.describe());
    if plan.account.is_some() {
        println!("password: from {PASSWORD_ENV} or a no-echo prompt (never printed or stored)");
    }
    match plan_mod::install_step(exists, running) {
        InstallStep::Create => println!("step: create the service, then start it"),
        InstallStep::Reconfigure { stop_first } => println!(
            "step: {}rewrite the existing service definition, then start it",
            if stop_first {
                "stop the running service, "
            } else {
                ""
            }
        ),
    }
    if legacy_task_exists() {
        println!(
            "step: end and delete the legacy `{SERVICE_NAME}` scheduled task and its launcher files"
        );
    }
    Ok(())
}

pub fn install(exe: &Path, cwd: &Path, opts: &InstallOptions) -> Result<(), String> {
    if require_admin(opts.elevate)? {
        return Ok(());
    }
    let plan = build_plan(exe, cwd, opts)?;
    let password = match &plan.account {
        Some(account) => Some(account_password(account)?),
        None => None,
    };
    remove_legacy_task()?;
    let info = service_info(&plan, password);
    let manager = connect(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|e| format!("cannot reach the service manager: {}", error_text(&e)))?;
    let access = ServiceAccess::QUERY_STATUS
        | ServiceAccess::QUERY_CONFIG
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START
        | ServiceAccess::STOP;
    let existing = open(&manager, access)?;
    let running = existing
        .as_ref()
        .and_then(|s| s.query_status().ok())
        .is_some_and(|s| s.current_state != ServiceState::Stopped);
    let service = match (
        plan_mod::install_step(existing.is_some(), running),
        existing,
    ) {
        (InstallStep::Reconfigure { stop_first }, Some(service)) => {
            if stop_first {
                stop_and_wait(&service)?;
            }
            service
                .change_config(&info)
                .map_err(|e| failure("update the service", &e))?;
            service
        }
        _ => manager
            .create_service(&info, access)
            .map_err(|e| failure("create the service", &e))?,
    };
    configure(&service)?;
    service
        .start::<OsString>(&[])
        .map_err(|e| failure("start the service", &e))?;
    wait_for(&service, ServiceState::Running)?;
    println!("service {SERVICE_NAME} installed and running");
    Ok(())
}

fn failure(what: &str, error: &Error) -> String {
    let hint = match os_code(error) {
        Some(1057 | 1069) => {
            " (check the account name and password; the account needs the 'Log on as a service' right)"
        }
        _ => "",
    };
    format!("cannot {what}: {}{hint}", error_text(error))
}

fn service_info(plan: &ServicePlan, password: Option<OsString>) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(&plan.name),
        display_name: OsString::from(&plan.name),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: PathBuf::from(&plan.exe),
        launch_arguments: plan.args.iter().map(OsString::from).collect(),
        dependencies: Vec::new(),
        account_name: Some(OsString::from(
            plan.account.as_deref().unwrap_or("LocalSystem"),
        )),
        account_password: password,
    }
}

fn configure(service: &Service) -> Result<(), String> {
    let step = |what: &str, result: Result<(), Error>| result.map_err(|e| failure(what, &e));
    step("set the description", service.set_description(DESCRIPTION))?;
    step("set delayed start", service.set_delayed_auto_start(true))?;
    step(
        "set the failure actions",
        service.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(FAILURE_RESET),
            reboot_msg: None,
            command: None,
            actions: Some(
                FAILURE_DELAYS
                    .iter()
                    .map(|delay| ServiceAction {
                        action_type: ServiceActionType::Restart,
                        delay: *delay,
                    })
                    .collect(),
            ),
        }),
    )?;
    step(
        "set the failure actions flag",
        service.set_failure_actions_on_non_crash_failures(true),
    )
}

fn wait_for(service: &Service, want: ServiceState) -> Result<(), String> {
    let deadline = Instant::now() + WAIT_LIMIT;
    loop {
        let state = service
            .query_status()
            .map_err(|e| failure("query the service", &e))?
            .current_state;
        if state == want {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the service did not reach {want:?} in 30s (now {state:?})"
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn stop_and_wait(service: &Service) -> Result<(), String> {
    let state = service
        .query_status()
        .map_err(|e| failure("query the service", &e))?
        .current_state;
    if state == ServiceState::Stopped {
        return Ok(());
    }
    if state != ServiceState::StopPending {
        service
            .stop()
            .map_err(|e| failure("stop the service", &e))?;
    }
    wait_for(service, ServiceState::Stopped)
}

fn account_password(account: &str) -> Result<OsString, String> {
    if let Some(password) = std::env::var_os(PASSWORD_ENV).filter(|p| !p.is_empty()) {
        return Ok(password);
    }
    prompt_password(account).map(OsString::from)
}

/// Reads a line from the console with echo off. Fails when stdin is not a console.
fn prompt_password(account: &str) -> Result<String, String> {
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    let no_console = || {
        format!(
            "no console to ask for the password of {account}: set {PASSWORD_ENV} or use --system"
        )
    };
    // SAFETY: GetStdHandle only reads the process's standard handle table.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut mode = 0_u32;
    // SAFETY: `handle` came from GetStdHandle and `mode` is a valid out pointer.
    if unsafe { GetConsoleMode(handle, &raw mut mode) } == 0 {
        return Err(no_console());
    }
    eprint!("Password for {account} (input hidden): ");
    // SAFETY: the same handle with a mode derived from its current mode.
    unsafe { SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) };
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    // SAFETY: restores the mode read above.
    unsafe { SetConsoleMode(handle, mode) };
    eprintln!();
    read.map_err(|e| format!("cannot read the password: {e}"))?;
    let password = line.trim_end_matches(['\r', '\n']).to_string();
    if password.is_empty() {
        return Err(format!(
            "an empty password is not accepted. A Windows service logs on with the account password: a PIN or fingerprint does not work, \
             and an account without a password cannot run services. Type the account password, set {PASSWORD_ENV}, or run \
             `llm-hub service install --system` to run as LocalSystem"
        ));
    }
    Ok(password)
}

fn legacy_task_exists() -> bool {
    std::process::Command::new("schtasks")
        .args(["/Query", "/TN", SERVICE_NAME])
        .output()
        .is_ok_and(|out| out.status.success())
}

fn legacy_launcher() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local)
            .join(SERVICE_NAME)
            .join(format!("{SERVICE_NAME}-service.cmd")),
    )
}

/// Removes the per-user Task Scheduler task older versions installed, and the hub it left
/// running, so the service can take the port. The launcher files go too, also when the task is
/// already gone: an older hub that finds the launcher believes the task exists and fails on
/// `schtasks /Run` ("service check failed").
fn remove_legacy_task() -> Result<(), String> {
    if legacy_task_exists() {
        println!("removing the legacy scheduled task `{SERVICE_NAME}`");
        if let Err(e) = run("schtasks", &["/End", "/TN", SERVICE_NAME]) {
            println!("note: {e} (task may not be running)");
        }
        let bind = format!("{SERVICE_BIND}:{SERVICE_PORT}");
        let recorded = crate::services::instance::read_pid(&bind)
            .filter(|pid| *pid != std::process::id())
            .filter(|pid| crate::services::instance::pid_runs_this_exe(*pid));
        if let Some(pid) = recorded {
            crate::services::instance::terminate(pid);
            for _ in 0..20 {
                if !crate::services::instance::pid_alive(pid) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if let Err(e) = run("schtasks", &["/Delete", "/TN", SERVICE_NAME, "/F"]) {
            // Clean the launcher anyway, then report the task failure.
            remove_legacy_launcher()?;
            return Err(e);
        }
    }
    remove_legacy_launcher()
}

fn remove_legacy_launcher() -> Result<(), String> {
    if let Some(launcher) = legacy_launcher() {
        for file in [launcher.with_extension("xml"), launcher] {
            if file.exists() {
                std::fs::remove_file(&file).map_err(|e| e.to_string())?;
                println!("removed {}", file.display());
            }
        }
    }
    Ok(())
}

/// The installed service's working directory, from its command line, or from a legacy task.
pub fn installed_working_dir() -> Option<PathBuf> {
    if let Some(service) = open_query().ok().flatten() {
        let config = service.query_config().ok()?;
        let line = config.executable_path.to_string_lossy().into_owned();
        return plan_mod::run_args_from_command_line(&line).map(|run| run.dir);
    }
    let xml = std::fs::read(legacy_launcher()?.with_extension("xml")).ok()?;
    super::service_manager::windows_task_working_dir(&xml)
}

pub fn uninstall() -> Result<(), String> {
    remove_legacy_task()?;
    let manager = connect(ServiceManagerAccess::CONNECT)
        .map_err(|e| format!("cannot reach the service manager: {}", error_text(&e)))?;
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let Some(service) = open(&manager, access)? else {
        println!("service {SERVICE_NAME} is not installed");
        return Ok(());
    };
    stop_and_wait(&service)?;
    service
        .delete()
        .map_err(|e| failure("delete the service", &e))?;
    println!("service {SERVICE_NAME} removed");
    Ok(())
}

pub fn status() -> Result<(), String> {
    let Some(service) = open_query()? else {
        if legacy_task_exists() {
            println!(
                "legacy scheduled task `{SERVICE_NAME}` found; run `llm-hub service install` to replace it with a Windows service"
            );
        }
        return Err(format!("service {SERVICE_NAME} is not installed"));
    };
    let state = service
        .query_status()
        .map_err(|e| failure("query the service", &e))?
        .current_state;
    let config = service
        .query_config()
        .map_err(|e| failure("read the service config", &e))?;
    println!("service: {SERVICE_NAME}");
    println!("state: {state:?}");
    println!("start type: {:?}", config.start_type);
    println!(
        "account: {}",
        config
            .account_name
            .map_or_else(|| "?".to_string(), |a| a.to_string_lossy().into_owned())
    );
    println!("command line: {}", config.executable_path.display());
    Ok(())
}

pub fn restart() -> Result<(), String> {
    let manager = connect(ServiceManagerAccess::CONNECT)
        .map_err(|e| format!("cannot reach the service manager: {}", error_text(&e)))?;
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::START;
    let service = open(&manager, access)?.ok_or("service is not installed")?;
    stop_and_wait(&service)?;
    service
        .start::<OsString>(&[])
        .map_err(|e| failure("start the service", &e))?;
    wait_for(&service, ServiceState::Running)
}

pub fn installed() -> Result<bool, String> {
    Ok(open_query()?.is_some())
}

pub fn running() -> bool {
    open_query()
        .ok()
        .flatten()
        .and_then(|s| s.query_status().ok())
        .is_some_and(|s| s.current_state == ServiceState::Running)
}

pub fn start() -> Result<(), String> {
    if running() {
        return Ok(());
    }
    let manager = connect(ServiceManagerAccess::CONNECT)
        .map_err(|e| format!("cannot reach the service manager: {}", error_text(&e)))?;
    let service = open(&manager, ServiceAccess::START)?.ok_or("service is not installed")?;
    service
        .start::<OsString>(&[])
        .map_err(|e| failure("start the service", &e))
}

/// The supervisor runs the hub as a child, and a handover sends no signal on Windows.
pub fn service_pid() -> Option<u32> {
    None
}

static RUN_ARGS: OnceLock<RunArgs> = OnceLock::new();
static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

/// `llm-hub service run`: connects to the SCM and blocks until the service stops.
pub fn run_service(args: RunArgs) -> Result<(), String> {
    let _ = LOG_DIR.set(args.dir.join(LOGS_DIR));
    let _ = RUN_ARGS.set(args);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(|e| {
        if os_code(&e) == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) {
            "`service run` is started by the Windows service manager, not from a console"
                .to_string()
        } else {
            error_text(&e)
        }
    })
}

fn supervisor_log(line: &str) {
    use std::io::Write;
    let Some(dir) = LOG_DIR.get() else { return };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("llm-hub.log"))
    {
        let _ = writeln!(file, "[service] {line}");
    }
}

fn service_main(_arguments: Vec<OsString>) {
    if let Err(error) = supervise_hub() {
        supervisor_log(&format!("service failed: {error}"));
    }
}

struct HubProcess(std::process::Child);

impl Supervised for HubProcess {
    fn exited(&mut self) -> bool {
        !matches!(self.0.try_wait(), Ok(None))
    }

    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn supervise_hub() -> Result<(), String> {
    let run = RUN_ARGS.get().ok_or("service arguments are missing")?;
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status_handle =
        service_control_handler::register(SERVICE_NAME, handler).map_err(|e| error_text(&e))?;
    let report = |state: ServiceState, accepted: ServiceControlAccept| {
        status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
    };
    report(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
    )
    .map_err(|e| error_text(&e))?;
    // The configured command line names the installed binary; an update replaces that file.
    let exe = std::env::args_os()
        .next()
        .map(PathBuf::from)
        .ok_or("the service has no executable path")?;
    plan_mod::supervise(
        || spawn_hub(&exe, run),
        &stop_rx,
        (Duration::from_millis(500), CHILD_RESTART_DELAY),
        supervisor_log,
    );
    let _ = report(ServiceState::Stopped, ServiceControlAccept::empty());
    Ok(())
}

fn spawn_hub(exe: &Path, run: &RunArgs) -> Result<HubProcess, String> {
    use std::os::windows::process::CommandExt;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(run.dir.join(LOGS_DIR).join("llm-hub.log"))
        .map_err(|e| format!("cannot open the log: {e}"))?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .current_dir(&run.dir)
        .envs(plan_mod::child_env(run.profile.as_deref()))
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(HubProcess)
        .map_err(|e| e.to_string())
}
