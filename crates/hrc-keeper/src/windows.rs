use anyhow::{Context, Result, bail, ensure};
use hrc_platform::{LocalListener, LocalStream};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{self, Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::System::{
    Console::{ATTACH_PARENT_PROCESS, AttachConsole},
    Threading::CREATE_NO_WINDOW,
};

mod explorer;

const USAGE: &str = "hrc-keeper run|ensure --name NAME [--root DIR] [--env-file PATH] [--grace-seconds 30] [--stdout PATH] [--stderr PATH] [--door-only] -- ABSOLUTE.exe [ARGS...]
hrc-keeper status|stop|start|restart|exit --name NAME [--root DIR]";

struct Config {
    name: String,
    socket: PathBuf,
    marker: PathBuf,
    log: PathBuf,
    stdout: Option<PathBuf>,
    stderr: Option<PathBuf>,
    env_file: Option<PathBuf>,
    grace: Duration,
    door: bool,
    command: Vec<String>,
}

pub fn run() -> Result<()> {
    let mut args = env::args().skip(1);
    let verb = args.next().context(USAGE)?;
    if verb != "ensure" && verb != "run" {
        // Reuse the caller's console for interactive controls, never allocate one.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    if matches!(verb.as_str(), "--help" | "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let serve = matches!(verb.as_str(), "run" | "ensure");
    ensure!(
        serve
            || matches!(
                verb.as_str(),
                "start" | "stop" | "restart" | "status" | "exit"
            ),
        USAGE
    );
    let home = PathBuf::from(hrc_common::home()?);
    let mut root = home.join("praesidium").join("var");
    let mut name = String::new();
    let (mut stdout, mut stderr) = (None, None);
    let mut env_file = None;
    let mut grace = 30;
    let mut door = false;
    // The registration scripts pass the scheduled arguments verbatim to
    // status and unregister so a custom root is resolved by the same parser.
    let options = serve || matches!(verb.as_str(), "status" | "stop" | "exit");
    while let Some(flag) = args.next() {
        let mut value = || args.next().context(USAGE);
        match flag.as_str() {
            "--name" => name = value()?,
            "--root" => root = value()?.into(),
            "--env-file" if options => {
                let path = PathBuf::from(value()?);
                ensure!(path.is_absolute(), "env file must be absolute");
                env_file = Some(path);
            }
            "--stdout" if options => stdout = Some(PathBuf::from(value()?)),
            "--stderr" if options => stderr = Some(PathBuf::from(value()?)),
            "--grace-seconds" if options => grace = value()?.parse()?,
            "--door-only" if options => door = true,
            "--" if options => break,
            _ => bail!("{USAGE}"),
        }
    }
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
        "invalid service name"
    );
    ensure!(
        root.is_absolute()
            && root.starts_with(&home)
            && !root
                .components()
                .any(|c| c == std::path::Component::ParentDir),
        "root must be inside USERPROFILE"
    );
    let socket = root.join("run").join("keeper").join(format!("{name}.sock"));
    ensure!(
        socket.as_os_str().len() < 108,
        "socket path too long: {}",
        socket.display()
    );
    if !serve {
        let mut stream = LocalStream::connect(&socket)
            .with_context(|| format!("keeper unavailable at {}", socket.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        writeln!(stream, "{verb}")?;
        let reply: Value = serde_json::from_reader(stream)?;
        if let Some(error) = reply["error"].as_str() {
            bail!("{error}")
        }
        println!("{reply}");
        return Ok(());
    }
    let command: Vec<_> = args.collect();
    ensure!(
        command.first().is_some_and(|s| {
            Path::new(s).is_absolute() && s.to_ascii_lowercase().ends_with(".exe")
        }),
        USAGE
    );
    ensure!(
        stdout.iter().chain(&stderr).all(|p| p.is_absolute()),
        "log paths must be absolute"
    );
    let config = Config {
        marker: root
            .join("state")
            .join("keeper")
            .join(format!("{name}.stopped")),
        log: root
            .join("logs")
            .join("hrc-runtime")
            .join(format!("keeper-{name}.log")),
        name,
        socket,
        stdout,
        stderr,
        env_file,
        grace: Duration::from_secs(grace),
        door,
        command,
    };
    fs::create_dir_all(config.socket.parent().unwrap())?;
    if verb == "ensure" {
        return explorer::ensure(&config)
            .inspect_err(|e| config.event("ensure_failed", json!({"reason":e.to_string()})));
    }
    supervise(config)
}

fn append(path: &Path) -> io::Result<File> {
    fs::create_dir_all(path.parent().unwrap())?;
    // Rust's Windows File defaults share read, write and delete, including rename.
    File::options().append(true).create(true).open(path)
}

impl Config {
    fn event(&self, event: &str, mut data: Value) {
        data["service"] = json!(self.name);
        let row = json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "level": if event == "ensure_failed" {"error"} else if event == "backoff" { "warn" } else { "info" },
            "component": "hrc-keeper",
            "event": format!("service.{event}"),
            "data": data,
        });
        if let Err(e) = append(&self.log).and_then(|mut log| writeln!(log, "{row}")) {
            eprintln!("keeper log: {e}");
        }
    }

    fn launch(&self) -> Result<Service> {
        let mut cmd = Command::new(&self.command[0]);
        cmd.creation_flags(CREATE_NO_WINDOW)
            .args(&self.command[1..])
            .stdin(Stdio::piped());
        let output = |p: &Option<PathBuf>| -> io::Result<Stdio> {
            Ok(match p {
                Some(path) => append(path)?.into(),
                None => Stdio::null(),
            })
        };
        cmd.stdout(output(&self.stdout)?)
            .stderr(output(&self.stderr)?);
        if let Some(path) = &self.env_file {
            apply_environment(&mut cmd, path)?;
        }
        let grant = self.door.then(|| uuid::Uuid::new_v4().to_string());
        if let Some(key) = &grant {
            cmd.env("HRC_KEEPER_SOCKET", &self.socket)
                .env("HRC_KEEPER_GRANT", key);
        }
        let child = cmd.spawn()?;
        self.event("launch", json!({"pid":child.id()}));
        Ok(Service {
            child,
            grant,
            since: Instant::now(),
        })
    }
}

// Read on each launch. Diagnostics go into the keeper log, so never
// include a line, key or value, even when parsing fails.
fn apply_environment(cmd: &mut Command, path: &Path) -> Result<()> {
    let file = File::open(path).context("cannot open service env file")?;
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let invalid = || anyhow::anyhow!("invalid service env file at line {}", index + 1);
        let line = line.map_err(|_| invalid())?;
        let line = line.trim_start_matches('\u{feff}').trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(invalid)?;
        if key.is_empty()
            || key.bytes().enumerate().any(|(i, b)| {
                !(b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
            })
            || key.eq_ignore_ascii_case("HRC_KEEPER_SOCKET")
            || key.eq_ignore_ascii_case("HRC_KEEPER_GRANT")
            || value.contains('\0')
        {
            return Err(invalid());
        }
        cmd.env(key, value);
    }
    Ok(())
}

struct Service {
    child: Child,
    grant: Option<String>,
    since: Instant,
}

struct Keeper {
    config: Config,
    child: Option<Service>,
    stopped: bool,
    stopping: Option<Instant>,
    retry: Instant,
    delay: u64,
    exiting: bool,
}

impl Keeper {
    fn backoff(&mut self, reason: String) {
        self.config
            .event("backoff", json!({"seconds":self.delay,"reason":reason}));
        self.retry = Instant::now() + Duration::from_secs(self.delay);
        self.delay = (2 * self.delay).clamp(1, 30);
    }

    fn tick(&mut self) -> Result<()> {
        if let Some(service) = &mut self.child {
            let overdue = self
                .stopping
                .is_some_and(|t| t.elapsed() >= self.config.grace);
            let (exit, forced) = match service.child.try_wait()? {
                Some(status) => (status, false),
                None if overdue => {
                    service.child.kill()?;
                    (service.child.wait()?, true)
                }
                None => return Ok(()),
            };
            self.config.event(
                "exit",
                json!({
                    "pid": service.child.id(),
                    "code": exit.code(),
                    "requested": self.stopping.is_some(),
                    "forced": forced,
                }),
            );
            if service.since.elapsed() >= Duration::from_secs(30) {
                self.delay = 0;
            }
            self.child = None;
            if self.stopping.take().is_none() {
                self.backoff(exit.to_string());
            }
        }
        if !self.stopped && Instant::now() >= self.retry {
            match self.config.launch() {
                Ok(service) => self.child = Some(service),
                Err(e) => self.backoff(e.to_string()),
            }
        }
        Ok(())
    }

    fn control(&mut self, line: &str) -> Result<Value> {
        let mut fields = line.split_ascii_whitespace();
        let verb = fields.next().context("empty request")?;
        let key = fields.next();
        ensure!(fields.next().is_none(), "invalid request");
        match verb {
            "exit" => {
                ensure!(
                    self.stopped && self.child.is_none(),
                    "exit requires a recorded stop and no service"
                );
                self.exiting = true;
            }
            "stop" | "restart" => {
                if self.config.door {
                    ensure!(
                        key.is_some()
                            && key == self.child.as_ref().and_then(|s| s.grant.as_deref()),
                        "use prae node stop or prae node restart"
                    );
                }
                if verb == "stop" {
                    // Presence alone means stopped, including a crash during this write.
                    File::options()
                        .create(true)
                        .write(true)
                        .truncate(false)
                        .open(&self.config.marker)?
                        .sync_all()?;
                    self.stopped = true;
                } else {
                    ensure!(!self.stopped, "stop recorded; use start");
                }
                self.config.event(verb, json!({}));
                if let Some(service) = &mut self.child {
                    self.stopping.get_or_insert_with(Instant::now);
                    service.child.stdin.take();
                }
                self.delay = 0;
                self.retry = Instant::now();
            }
            "start" => {
                ensure!(self.stopping.is_none(), "shutdown in progress");
                if self.stopped {
                    fs::remove_file(&self.config.marker)?;
                    self.stopped = false;
                }
                self.config.event("start", json!({}));
                self.delay = 0;
                self.retry = Instant::now();
            }
            "status" => (),
            _ => bail!("invalid operation"),
        }
        let child = self.child.as_ref().map(|s| &s.child);
        let created = child.map(hrc_platform::child_creation_time).transpose()?;
        Ok(json!({
            "keeperPid": process::id(),
            "doorOnly": self.config.door,
            "graceSeconds": self.config.grace.as_secs(),
            "servicePid": child.map(Child::id),
            "serviceCreated": created.map(|v| v.to_string()),
            "stopped": self.stopped,
            "stdout": self.config.stdout,
            "stderr": self.config.stderr,
            "keeperLog": self.config.log,
        }))
    }
}

fn listen(path: &Path) -> Result<LocalListener> {
    if path.try_exists()? {
        match LocalStream::connect(path) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path)?,
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("keeper already listening"),
        }
    }
    Ok(LocalListener::bind(path)?)
}

fn lock_file(path: &Path) -> io::Result<File> {
    File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

fn acquire(socket: &Path) -> Result<Option<File>> {
    let lock = lock_file(&socket.with_extension("lock"))?;
    match hrc_platform::try_lock(&lock) {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn supervise(config: Config) -> Result<()> {
    fs::create_dir_all(config.marker.parent().unwrap())?;
    let _lock = acquire(&config.socket)?.context("keeper already running")?;
    let listener =
        listen(&config.socket).with_context(|| format!("binding {}", config.socket.display()))?;
    let mut keeper = Keeper {
        stopped: config.marker.try_exists()?,
        config,
        child: None,
        stopping: None,
        retry: Instant::now(),
        delay: 0,
        exiting: false,
    };

    // A stalled client must not delay crash recovery or grace deadlines.
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        for connection in listener.incoming() {
            let Ok(mut stream) = connection else { break };
            let timeout = Some(Duration::from_secs(2));
            if stream.set_read_timeout(timeout).is_err()
                || stream.set_write_timeout(timeout).is_err()
            {
                continue;
            }
            let mut line = String::new();
            if BufReader::new((&mut stream).take(128))
                .read_line(&mut line)
                .is_ok()
                && line.ends_with('\n')
                && tx.send((stream, line)).is_err()
            {
                break;
            }
        }
    });
    loop {
        keeper.tick()?;
        let wait = if keeper.child.is_some() {
            Duration::from_millis(50)
        } else if keeper.stopped {
            Duration::from_secs(3600)
        } else {
            keeper.retry.saturating_duration_since(Instant::now())
        };
        match rx.recv_timeout(wait) {
            Ok((mut stream, line)) => {
                let reply = keeper
                    .control(&line)
                    .unwrap_or_else(|e| json!({"error":e.to_string()}));
                let _ = writeln!(stream, "{reply}");
                if keeper.exiting {
                    return Ok(());
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(_) => bail!("keeper listener failed"),
        }
    }
}
