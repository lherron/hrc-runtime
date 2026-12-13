# Windows service keeper

Build with `cargo xwin build --manifest-path crates/Cargo.toml --locked --target x86_64-pc-windows-msvc -p hrc-keeper`.

The keeper uses the Windows GUI subsystem so Task Scheduler does not open
a console. It creates the service with CREATE_NO_WINDOW. Pipe the result
in PowerShell so the shell waits for the process and captures its output,
for example `& $keeper status --name hrc | Out-String`. Check
`$LASTEXITCODE` before consuming the JSON.

```text
hrc-keeper.exe run|ensure --name NAME [--root DIR] [--env-file PATH] [--grace-seconds N] [--stdout PATH] [--stderr PATH] [--door-only] -- ABSOLUTE.exe [ARGS...]
hrc-keeper.exe status|stop|start|restart|exit --name NAME [--root DIR]
hrc-keeper.exe --help
```

NAME uses ASCII letters, digits, underscores and hyphens. DIR defaults to
`%USERPROFILE%\praesidium\var`. Use the same absolute directory under the
profile for every invocation. Keep `DIR\run\keeper\NAME.sock` under 108
UTF-8 bytes. The lock and control socket are per service. The durable marker
is `DIR\state\keeper\NAME.stopped`.

The service must shut down on stdin EOF. Set grace to **45 seconds for HRC**
and 30 seconds (the default) for the kernel. After grace the keeper kills
only its direct child. Supply absolute stdout and stderr paths to append on
each launch. Omitted streams go to the null device. Keeper events go to
`DIR\logs\hrc-runtime\keeper-NAME.log`.

Pass `--env-file "C:\absolute\owner.env"` in `-KeeperOptions` to override
inherited variables for the service. The keeper rereads this UTF-8 file
before every launch. Use one `KEY=VALUE` per line with ASCII identifiers,
blank lines and whole-line `#` comments. Everything after the first equals
sign is literal, including spaces, quotes and further equals signs.
Use unquoted values for compatibility with systemd. Missing or invalid files
cause launch backoff. Diagnostics identify malformed lines by number.
`HRC_KEEPER_SOCKET` and `HRC_KEEPER_GRANT` are reserved in any case.
Only the path appears in the scheduled action. Keep the file private.

Control commands require a running keeper. Success prints JSON. Failure
writes stderr and exits nonzero. A successful change acknowledges the
request. Poll status for the resulting process transition.

* `status` returns keeperPid, servicePid, serviceCreated (decimal Windows
  FILETIME string), stdout, stderr, keeperLog and stopped (boolean).
  It also returns doorOnly and graceSeconds. Missing child fields and omitted stream paths are null.
* `exit` ends the keeper only when stopped is true and the child is gone.
* `stop` flushes the marker before closing stdin. The keeper stays up.
* `start` clears a recorded stop and requests immediate launch. Wait for
  any shutdown to finish first.
* `restart` closes stdin and relaunches on exit. A recorded stop refuses
  restart. Unrequested exits, including code zero, and launch failures
  retry after 0, 1, 2, 4, 8, 16 and then 30 seconds indefinitely. A run of
  at least 30 seconds resets the delay.

Use `--door-only` for HRC. Direct stop and restart are refused. Use
`prae node stop` or `prae node restart`. The daemon receives
`HRC_KEEPER_SOCKET` and a fresh per-launch `HRC_KEEPER_GRANT` UUID.
Keep both out of descendant environments and logs. Only after admission,
send `stop UUID\n` or `restart UUID\n` on that local socket. Read one
JSON line (status on success, an error field on refusal) before exiting.

## Task Scheduler

Keep [register.ps1](register.ps1), [unregister.ps1](unregister.ps1),
control.ps1 and logon.xml together in the release’s keeper directory.
The script registers a new task for the signed-in user, with the service
name as its task name. Supply absolute executable paths and Windows-quoted
command strings. The working directory defaults to the keeper's directory.

```powershell
.\register.ps1 -Name example -Keeper 'C:\Tools\hrc-keeper.exe' `
  -ServiceCommand '"C:\Program Files\Example\service.exe" --stop-on-stdin-eof' `
  -KeeperOptions '--grace-seconds 30 --stdout "C:\Logs\example.log"'
```

Registration refuses an existing task. It immediately runs `ensure` and
waits for a keeper response. An enabled service starts automatically.
A registration-time trigger and a logon trigger each repeat every minute
indefinitely with IgnoreNew. There is no execution limit, elevation,
battery requirement or idle requirement.

The scheduled action must be `ensure`. It exits silently when the keeper
lock is held. Otherwise it asks the interactive desktop’s Explorer to
launch `run` so the service can start detached seat supervisors. A direct
Task Scheduler launch of `run` inherits a job that denies breakaway.
An interactive sign-in with a running Explorer is required.

Use `.\unregister.ps1 -Name example` to stop an ordinary service and wait
for it to exit. For HRC, first obtain an authorized stop with
`prae node stop`. Unregistration asks the stopped keeper to exit and then
removes the task. A refused exit leaves the registration intact. The
stop marker remains across registration. Use `start` to clear it.
