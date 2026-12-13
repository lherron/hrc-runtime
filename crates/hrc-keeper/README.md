# Windows service keeper

Build with `cargo xwin build --manifest-path crates/Cargo.toml --locked --target x86_64-pc-windows-msvc -p hrc-keeper`.

The keeper uses the Windows GUI subsystem so Task Scheduler does not open
a console. It creates the service with CREATE_NO_WINDOW. Pipe the result
in PowerShell so the shell waits for the process and captures its output,
for example `& $keeper status --name hrc | Out-String`. Check
`$LASTEXITCODE` before consuming the JSON.

```text
hrc-keeper.exe run --name NAME [--root DIR] [--grace-seconds N] [--stdout PATH] [--stderr PATH] [--door-only] -- ABSOLUTE.exe [ARGS...]
hrc-keeper.exe status|stop|start|restart --name NAME [--root DIR]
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

Control commands require a running keeper. Success prints JSON. Failure
writes stderr and exits nonzero. A successful change acknowledges the
request. Poll status for the resulting process transition.

* `status` returns keeperPid, servicePid, serviceCreated (decimal Windows
  FILETIME string), stdout, stderr, keeperLog and stopped (boolean).
  Missing child fields and omitted stream paths are null.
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

Use [register.ps1](register.ps1) and [logon.xml](logon.xml) together.
The script registers a new task for the signed-in user, with the service
name as its task name. Supply absolute executable paths and Windows-quoted
command strings. The working directory defaults to the keeper's directory.

```powershell
.\register.ps1 -Name example -Keeper 'C:\Tools\hrc-keeper.exe' `
  -ServiceCommand '"C:\Program Files\Example\service.exe" --stop-on-stdin-eof' `
  -KeeperOptions '--grace-seconds 30 --stdout "C:\Logs\example.log"'
```

Registration arms a time trigger starting at registration and a logon
trigger. Both repeat every minute indefinitely. IgnoreNew leaves a live
keeper alone, including one holding a recorded stop. There is no execution
limit, elevation, battery requirement or idle requirement.

For immediate launch use `schtasks /Run /TN example`. Manual launch alone
does not arm the logon repetition. On alphawin neither manual launch nor a
one-time trigger with RestartOnFailure set to one minute recovered a killed
keeper within 155 seconds. The repeating time trigger covers the interval
before the next real logon.
