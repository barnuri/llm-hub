# Service and updates

## Install

Pick one way:

- **Install script**, macOS and Linux:

  ```sh
  curl -fsSL https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.sh | sh
  ```

- **Install script**, Windows PowerShell 5.1 or 7:

  ```powershell
  irm https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.ps1 | iex
  ```

  The script downloads the latest `llm-hub-windows-x86_64.exe`, verifies a release checksum when
  one exists, and reports when the release publishes no checksum. It saves `llm-hub.exe` under
  `%LOCALAPPDATA%\llm-hub\bin`, adds that folder to the USER PATH, and creates `$HOME\llm-hub\.env`
  with managed defaults. It does not need admin rights or an execution-policy change.

  Pass flags through a script block:

  ```powershell
  & ([scriptblock]::Create((irm https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.ps1))) -NoService -Dir C:\x
  ```

  The same `irm | iex` form cannot accept flags after the pipeline. Set `LLM_HUB_INSTALL_ARGS`
  before that form. The installer parses this value as arguments and does not evaluate commands
  from it:

  ```powershell
  $env:LLM_HUB_INSTALL_ARGS = '-NoService -Dir "C:\llm hub"'
  irm https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.ps1 | iex
  ```

  `-InstallDir C:\bin` and `LLM_HUB_INSTALL_DIR` override the binary folder. `-ForceEnv` replaces
  managed `.env` values. `-Copilot` mirrors the Unix installer's GitHub Copilot setup and supports
  `-Profile`, `-AuthFlow`, `-DeviceLogin`, and `-SkipGhLogin`.

  CI and offline installs can use a local binary:

  ```powershell
  & .\scripts\install.ps1 -BinaryPath C:\download\llm-hub.exe -Dir C:\data
  & .\scripts\install.ps1 -SkipDownload -InstallDir C:\bin -Dir C:\data -NoService
  & .\scripts\install.ps1 -SkipInstall -NoService
  ```

  `-SkipDownload` uses `-BinaryPath` or an existing `llm-hub` on PATH. `-SkipInstall` uses only an
  existing `llm-hub`. `-Proxy http://proxy.example:8080` selects an explicit proxy for downloads.
  The script also reads `HTTPS_PROXY` and `HTTP_PROXY`. Certificate failures stop the install with
  a message to configure the corporate certificate or proxy. The script never bypasses TLS checks.

- **Release binary.** Download it from [releases](https://github.com/barnuri/llm-hub/releases).
  On Windows, download `llm-hub-windows-x86_64.exe` and rename it to `llm-hub.exe`.
- **From source.** Run `cargo build --release` in a clone. The binary is at
  `target/release/llm-hub`, or `target\release\llm-hub.exe` on Windows. To build on Windows,
  install the Visual Studio C++ build tools first. A binary that runs from the checkout updates
  from source. See [Updates](#updates).

## Service

```sh
cd ~/llm-hub   # the directory with .env
llm-hub service install
llm-hub service status
llm-hub service uninstall
```

`service install` registers an always-on service:

- **macOS:** a launchd LaunchAgent (`com.barnuri.llm-hub`). Install also adds the binary to the
  Application Firewall allow list, and sudo can ask for your password. Without that entry, macOS
  drops LAN connections to unsigned background binaries on every port.
- **Linux:** a systemd user unit (`llm-hub`). Run `loginctl enable-linger $USER` to start it at
  boot without a login session.
- **Windows:** a Task Scheduler logon task (`llm-hub`). It needs no admin rights. It runs
  `%LOCALAPPDATA%\llm-hub\llm-hub-service.cmd`, which changes to the install directory and starts
  the hub again whenever it exits. The hub runs in a console window. Closing the window stops it
  until the next logon or `schtasks /Run /TN llm-hub`.

The service definition stores:

- The directory you ran `service install` from. The service reads that directory's `.env`.
  A reinstall keeps the installed directory when it still holds `.env` or `llm-hub.db` and you
  run `service install` from another directory. It prints `keeping the service working
  directory <dir>`. Run `llm-hub service install --here` to move the service to the current
  directory. When no service is installed, or the installed directory has neither file,
  `service install` uses the current directory. `service handover` installs the same way when no
  healthy hub serves the port.
- `LLM_HUB_PORT=8888` and `LLM_HUB_BIND=0.0.0.0`. These win over `.env`, so a service always
  listens on `0.0.0.0:8888`.
- `LLM_HUB_SERVICE=1`, so restarts and updates leave the restart to the service manager.

Logs go to `logs/llm-hub.log` in that directory. Managed processes log to `logs/<profile>.log`.

Run `service install` again after an update to pick up changes to the service definition. It is
safe to run on an installed service.

The Windows install script installs and starts that task, waits for
`http://127.0.0.1:8888/healthz`, and prints the version, URL and `logs\llm-hub.log` path. The script
is safe to run again. It replaces the binary with the latest release and preserves existing `.env`
values unless `-ForceEnv` is set. `-NoService` skips Task Scheduler setup.

When Tailscale is on PATH, the installer prints the PC's Tailscale IPv4 address and this peer
command. Use it only when the peer feature is installed:

```text
llm-hub peer add <name> http://<this-ip>:8888
```

For inbound access, run the printed firewall command only from an elevated PowerShell. It allows
TCP 8888 from the Tailscale `100.64.0.0/10` range only. The installer never changes the firewall.

To remove the Windows task, USER PATH entry and executable while keeping the settings folder:

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.ps1))) -Uninstall
```

Use the same `-InstallDir` or `LLM_HUB_INSTALL_DIR` used during install. Add `-Purge` to remove the
settings folder too.

### Deploy without dropping requests

`service install` restarts the service, so requests sent during the restart can fail. To deploy a
new binary to a running service, run the new binary from the install directory instead:

```sh
cd ~/llm-hub
/path/to/new/llm-hub service handover
```

1. The new binary starts a second hub on the service port, beside the running one
   (`SO_REUSEPORT`), with the service environment, and logs to `logs/llm-hub.log`.
2. When the new hub writes its PID file and answers `/healthz`, the old hub gets SIGTERM. It stops
   accepting connections, finishes its open requests and exits.
3. When the new hub exits, does not listen within 60 seconds, or fails 30 `/healthz` probes
   (500 ms apart), handover stops it, gives the PID file back to the old hub and exits with an
   error. The old hub keeps serving.

When no healthy hub serves the port, `service handover` runs `service install`. It does not
rewrite the service definition, so run `service install` after a change to the definition.

The new hub runs outside the service manager. The service manager's own process waits while it
serves and takes over the port when it exits. Local model processes start in the new hub after the
old hub has exited, so a local model is unavailable while the old hub drains. Windows has no
handover: there `service handover` always runs `service install`.

### Service PATH

launchd and systemd start the service with a minimal `PATH` that does not include Homebrew. Any
program the hub starts must be reachable from that `PATH`:

- For `gh`, set `LLM_HUB_<NAME>_GH_PATH` to an absolute path.
- For a managed `COMMAND`, start it with `/usr/bin/env PATH=/opt/homebrew/bin:/usr/bin:/bin`.
  This covers programs that the command itself runs, such as `npx` or `ffmpeg`.

## Docker

```sh
docker build -t llm-hub .
docker run --rm -p 8410:8410 --env-file .env -e LLM_HUB_BIND=0.0.0.0 llm-hub
```

## Updates

Auto-update is on by default. The hub checks GitHub releases on startup and on the schedule set by
`LLM_HUB_UPDATE_SCHEDULE` (default `24h`). Accepted presets are `1h`, `6h`, `12h`, and `24h`.
Custom five-field cron expressions run in UTC, with the fields minute, hour, day of month, month,
and day of week. The preset interval starts when the hub starts; a cron schedule uses the next
matching UTC minute. Set `LLM_HUB_AUTO_UPDATE=false` to keep scheduled checks report-only.

The **Settings → Update** page shows the schedule and next check time. It can change the schedule,
toggle automatic installation, run **Check for updates** without installing, or use **Install now**
to install an available release. It disables controls that a process environment variable pins or
that `LLM_HUB_CONFIG_READONLY=true` blocks. Source installs show the source-checkout state instead
of a release version.

The check result includes up to 100 comparison commits, each with its short SHA and subject. It also
returns `changes_truncated` when the list is capped and `compare_url` for the full diff. If GitHub
cannot provide the comparison, the check still succeeds with an empty `changes` list and a full-diff
link when one is available.

```sh
llm-hub update   # update once
```

Scheduled and manual installs for a running service use service handover after the replacement
binary is ready: the new process starts beside the old one, passes `/healthz`, and takes over while
the old process drains its open requests. This is the zero-downtime update path. Unmanaged installs
use a binary swap and require a restart. The update status records which path was used.

The protected `POST /api/update/install` endpoint installs an available release on demand and
returns 403 when config writes are disabled.

### Release streams

llm-hub publishes one release stream. mistral.rs is not part of the binary: `mistralrs` registry rows run an external `mistralrs` server (see `docs/local-models.md`).

### Source installs

The updater resolves symlinks first. A binary counts as a source install when its real path is
inside a git checkout of llm-hub. A `PATH` link that points into the checkout counts too.

- A source install updates with `git pull --ff-only` and `cargo build --release`, not a download.
- Auto-update skips the pull while the checkout has uncommitted changes.
- A manual `llm-hub update` still runs the pull. If the pull cannot apply, git reports the
  conflict and the update fails.
- A copy from `cargo install --path .` lives outside the checkout, so it updates from release
  binaries.

### Windows

The PowerShell quick installer always selects the latest published release when run again. Existing
managed `.env` values stay unchanged unless `-ForceEnv` is set. An installed service keeps its
settings directory.

Windows cannot overwrite a running `.exe`. The built-in updater renames it to `llm-hub.old.exe`
first and removes that file on the next update. Scheduled updates use the Windows Task Scheduler
reinstall path because Windows does not support the handover flow.
