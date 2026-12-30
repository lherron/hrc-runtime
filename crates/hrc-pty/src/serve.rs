//! `hrc-pty serve`: the per-seat supervisor (spec §4.1–§4.7). It owns the pty,
//! Claude Code and the broker as their real parent, tees Claude's output into
//! a headless libghostty-vt terminal, relays bytes to attach clients, and
//! answers Claude's startup queries while no read-write client is attached.
use crate::overlay::{Canvas, Clicks, Hit, Overlay, Owed};
use crate::responder::{Live, RECORDED, Responder};
use crate::rpc;
use crate::vt::{KittyImage, KittyPlacement, Vt};
use anyhow::{Context, bail};
use base64::Engine;
use hrc_platform::{LocalListener, LocalStream};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
use platform::{KILL, Terminal, signal_child};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows as platform;

const PROTOCOL: &str = "hrc-pty/1";
const KITTY_STORAGE_LIMIT: u64 = 256 * 1024 * 1024;
const CLIENT_QUEUE: usize = 8192;
pub(crate) struct ServeArgs {
    pub(crate) socket: PathBuf,
    pub(crate) broker_argv: Vec<String>,
    pub(crate) broker_stderr: Option<PathBuf>,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) runtime_id: Option<String>,
    pub(crate) token_file: Option<PathBuf>,
    pub(crate) answers: Option<PathBuf>,
    pub(crate) log: Option<PathBuf>,
    pub(crate) foreground: bool,
}

#[derive(Clone, Default)]
struct ProcInfo {
    pid: Option<u32>,
    running: bool,
    code: Option<i32>,
    signal: Option<i32>,
}

impl ProcInfo {
    fn json(&self) -> Value {
        let state = match (self.pid, self.running) {
            (None, _) => "none",
            (Some(_), true) => "running",
            (Some(_), false) => "exited",
        };
        json!({"pid": self.pid, "state": state, "code": self.code, "signal": self.signal})
    }
}

struct AttachedClient {
    tx: SyncSender<Arc<[u8]>>,
    read_only: bool,
    cols: u16,
    rows: u16,
    cell_px: Option<(u32, u32)>,
    /// `hrc-pty attach` ran with `SSH_CONNECTION` set (Loggia's SSH relay).
    remote: bool,
    /// The last `CSI I`/`CSI O` this client's terminal sent; true until the first.
    focused: bool,
    stream: LocalStream,
}

struct PendingAttach {
    cols: u16,
    rows: u16,
    read_only: bool,
    remote: bool,
    cell_px: Option<(u32, u32)>,
}

struct State {
    vt: Option<Vt>,
    terminal: Option<Terminal>,
    child: ProcInfo,
    /// Bumped by every spawn; an output loop of an earlier pty stops feeding
    /// the model when it sees a newer one.
    child_gen: u64,
    broker: ProcInfo,
    /// The broker's process group, until a waiter has seen it empty.
    broker_group: Option<Arc<hrc_platform::ProcessTree>>,
    size: (u16, u16),
    cell_px: Option<(u32, u32)>,
    clients: HashMap<String, AttachedClient>,
    pending: HashMap<String, PendingAttach>,
    responder: Responder,
    overlay: Option<Overlay>,
    /// A closed picture is still on the viewers' screens.
    erase_overlay: bool,
    answered: Vec<Value>,
    bytes_out: u64,
    bytes_in: u64,
    started: Instant,
    shutting_down: bool,
}

impl State {
    fn read_write_clients(&self) -> usize {
        self.clients.values().filter(|c| !c.read_only).count()
    }

    /// The byte relay must fit every writable window, including SSH clients.
    fn recompute_size(&mut self) {
        let writable = self.read_write_clients() > 0;
        let size = self
            .clients
            .values()
            .filter(|c| !writable || !c.read_only)
            .map(|c| (c.cols, c.rows))
            .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)));
        if let Some((cols, rows)) = size
            && self.size != (cols, rows)
            && let Err(e) = self.apply_size(cols, rows, None)
        {
            log(&e.to_string());
        }
    }

    /// The area every viewer can show, for the picture over the terminal.
    fn canvas(&self) -> Canvas {
        let (cols, rows) = self
            .clients
            .values()
            .map(|c| (c.cols, c.rows))
            .fold(self.size, |a, b| (a.0.min(b.0), a.1.min(b.1)));
        Canvas {
            cols,
            rows,
            cell_px: self.cell_px,
        }
    }

    /// Send `bytes`, then whatever the picture is owed, to every viewer in one
    /// write. The picture waits for the next output while the program is
    /// inside a sequence or its cursor is about to wrap: moving the cursor
    /// there would change what the program draws.
    fn send_with_overlay(&mut self, mut bytes: Vec<u8>) {
        let canvas = self.canvas();
        if let Some(vt) = self.vt.as_ref()
            && (self.erase_overlay || self.overlay.is_some())
            && vt.continuation().is_empty()
        {
            if std::mem::take(&mut self.erase_overlay) {
                bytes.extend(Overlay::erase());
            }
            if let Some(overlay) = self.overlay.as_mut()
                && !vt.pending_wrap()
                && let Some(owed) = overlay.owed.take()
            {
                bytes.extend(overlay.draw(owed, &canvas, vt.mouse_tracking()));
                let (x, y) = vt.cursor();
                bytes.extend(format!("\x1b[{};{}H", y + 1, x + 1).into_bytes());
            }
        }
        if !bytes.is_empty() {
            self.broadcast(Arc::from(bytes));
        }
    }

    /// Queue `bytes` for every viewer; one that can't keep up is dropped.
    fn broadcast(&mut self, bytes: Arc<[u8]>) {
        let previous_clients = self.clients.len();
        self.clients
            .retain(|_, client| match client.tx.try_send(bytes.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                    let _ = client.stream.shutdown(std::net::Shutdown::Both);
                    false
                }
            });
        if self.clients.len() != previous_clients {
            self.recompute_size();
        }
    }

    fn clear_overlay(&mut self) -> bool {
        let cleared = self.overlay.take().is_some();
        if cleared {
            self.erase_overlay = true;
            self.send_with_overlay(Vec::new());
        }
        cleared
    }

    fn apply_size(
        &mut self,
        cols: u16,
        rows: u16,
        cell_px: Option<(u32, u32)>,
    ) -> anyhow::Result<()> {
        if cols == 0 || rows == 0 {
            return Ok(());
        }
        if cell_px.is_some() {
            self.cell_px = cell_px;
        }
        let (cw, ch) = self.cell_px.unwrap_or((0, 0));
        if let Some(fd) = &self.terminal {
            platform::set_winsize(fd, cols, rows, cw, ch)?;
        }
        self.size = (cols, rows);
        // Drawn with the program's own repaint, which a resize brings.
        if let Some(overlay) = self.overlay.as_mut() {
            overlay.owe(Owed::Place);
        }
        if let Some(vt) = self.vt.as_mut() {
            vt.resize(cols, rows, cw, ch);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Master {
    file: Option<File>,
    last_human_input: Option<Instant>,
}

impl Master {
    fn human_idle_ms(&self) -> Option<u64> {
        self.last_human_input
            .map(|stamp| stamp.elapsed().as_millis() as u64)
    }

    fn write(&mut self, bytes: &[u8]) -> bool {
        match self.file.as_mut() {
            Some(file) => file.write_all(bytes).is_ok(),
            None => false,
        }
    }
}

struct Shared {
    state: Mutex<State>,
    child_exit: Condvar,
    master: Mutex<Master>,
    subscribers: Mutex<Vec<SyncSender<Value>>>,
    socket: PathBuf,
    pid_file: PathBuf,
    token_file: PathBuf,
}

impl Shared {
    fn emit(&self, method: &str, params: Value) {
        log(&format!("event {method} {params}"));
        let frame = rpc::notification(method, params);
        self.subscribers
            .lock()
            .unwrap()
            .retain(|tx| tx.try_send(frame.clone()).is_ok());
    }

    fn write_master(&self, bytes: &[u8]) -> bool {
        self.master.lock().unwrap().write(bytes)
    }
}

fn log(line: &str) {
    eprintln!("[hrc-pty {}] {line}", unix_ms());
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub(crate) fn run(args: ServeArgs) -> anyhow::Result<()> {
    #[cfg(windows)]
    anyhow::ensure!(
        args.cols <= i16::MAX as u16 && args.rows <= i16::MAX as u16,
        "ConPTY dimensions exceed 32767"
    );
    let socket = absolute(&args.socket)?;
    #[cfg(windows)]
    anyhow::ensure!(
        socket.as_os_str().len() < 108,
        "AF_UNIX path too long (108 bytes including NUL): {}",
        socket.display()
    );
    let ipc_dir = socket
        .parent()
        .context("socket path has no directory")?
        .to_path_buf();
    let log_path = args
        .log
        .clone()
        .unwrap_or_else(|| ipc_dir.join("hrcpty.log"));
    let ready = if args.foreground {
        None
    } else {
        Some(hrc_platform::daemonize(&log_path)?)
    };
    // Whatever happens, the waiting parent hears it and the pipe closes.
    match start(&args, socket, &ipc_dir) {
        Ok(_shared) => {
            if let Some(mut ready) = ready {
                let _ = write!(ready, "ready {}", std::process::id());
            }
            // Every exit goes through `shutdown`, which ends the process.
            loop {
                std::thread::park();
            }
        }
        Err(error) => {
            if let Some(mut ready) = ready {
                let _ = write!(ready, "{error:#}");
            }
            Err(error)
        }
    }
}

fn absolute(path: &Path) -> anyhow::Result<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    })
}

fn start(args: &ServeArgs, socket: PathBuf, ipc_dir: &Path) -> anyhow::Result<Arc<Shared>> {
    #[cfg(unix)]
    let sigset = platform::block_signals();
    crate::vt::install_png_decoder();
    let answers = match &args.answers {
        Some(path) => {
            fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?
        }
        None => RECORDED.to_owned(),
    };
    let responder = Responder::load(&answers).context("responder answers")?;
    if socket.exists() {
        match LocalStream::connect(&socket) {
            Ok(_) => bail!("{} is already served", socket.display()),
            #[cfg(windows)]
            Err(e) if e.kind() != std::io::ErrorKind::ConnectionRefused => {
                return Err(e).context(format!("probe {}", socket.display()));
            }
            Err(_) => {}
        }
        fs::remove_file(&socket)?;
    }
    let listener =
        LocalListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;
    #[cfg(unix)]
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let pid_file = ipc_dir.join("hrcpty.pid");
    hrc_platform::write_supervisor(&pid_file)?;
    let cell_px = responder.recorded_cell_px();
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            vt: None,
            terminal: None,
            child: ProcInfo::default(),
            child_gen: 0,
            broker: ProcInfo::default(),
            broker_group: None,
            size: (args.cols.max(1), args.rows.max(1)),
            cell_px,
            clients: HashMap::new(),
            pending: HashMap::new(),
            responder,
            overlay: None,
            erase_overlay: false,
            answered: Vec::new(),
            bytes_out: 0,
            bytes_in: 0,
            started: Instant::now(),
            shutting_down: false,
        }),
        child_exit: Condvar::new(),
        master: Mutex::new(Master::default()),
        subscribers: Mutex::new(Vec::new()),
        socket,
        pid_file,
        token_file: args
            .token_file
            .clone()
            .unwrap_or_else(|| ipc_dir.join("attach.token")),
    });
    log(&format!(
        "serving {} pid {} runtime {}",
        shared.socket.display(),
        std::process::id(),
        args.runtime_id.as_deref().unwrap_or("-")
    ));
    #[cfg(windows)]
    platform::init_conpty()?;
    if !args.broker_argv.is_empty() {
        spawn_broker(&shared, &args.broker_argv, args.broker_stderr.as_deref())?;
    }
    #[cfg(unix)]
    {
        let signals = shared.clone();
        std::thread::spawn(move || platform::signal_loop(signals, sigset));
    }
    let accept = shared.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let shared = accept.clone();
            std::thread::spawn(move || handle_connection(shared, stream));
        }
    });
    Ok(shared)
}

fn spawn_broker(
    shared: &Arc<Shared>,
    argv: &[String],
    stderr: Option<&Path>,
) -> anyhow::Result<()> {
    let stderr = match stderr {
        Some(path) => Stdio::from(OpenOptions::new().create(true).append(true).open(path)?),
        None => Stdio::null(),
    };
    let mut cmd = Command::new(&argv[0]);
    platform::prepare_broker(&mut cmd);
    // Its own process group: whatever the broker starts (Codex's app-server)
    // is signalled with it, and the pty child, its own session, is not.
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .env("PRAESIDIUM_CALLER", "hrc-pty");
    let (mut child, group) =
        hrc_platform::spawn_tree(&mut cmd).with_context(|| format!("spawn broker {}", argv[0]))?;
    let pid = child.id();
    let group = Arc::new(group);
    {
        let mut st = shared.state.lock().unwrap();
        st.broker = ProcInfo {
            pid: Some(pid),
            running: true,
            code: None,
            signal: None,
        };
        st.broker_group = Some(group.clone());
    }
    log(&format!("broker pid {pid} (own process group)"));
    let shared = shared.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        let (code, signal) = status.map(platform::exit).unwrap_or((None, None));
        {
            let mut st = shared.state.lock().unwrap();
            st.broker.running = false;
            st.broker.code = code;
            st.broker.signal = signal;
        }
        // Any broker exit ends what it started (T-12162 §4.2 step 7): rusthrc
        // crash-marks the runtime without ending the lease, so nothing else
        // would stop an app-server the broker leaves behind.
        group.end(Duration::from_secs(5), log);
        shared.state.lock().unwrap().broker_group = None;
        // REV 4: no respawn. rusthrc treats the b.sock close as the runtime's
        // crash; Claude, attach and capture are untouched.
        shared.emit(
            "broker.exited",
            json!({"pid": pid, "code": code, "signal": signal}),
        );
    });
    Ok(())
}

/// End of lease (§4.6): the child gets 5 s after its TERM, then KILL; the
/// broker's process group is TERMed, and KILLed if a member outlives the same
/// 5 s, whether or not the broker itself is still alive (T-12162 §4.2 step 9);
/// clients see the socket close and exit 0.
fn shutdown(shared: &Arc<Shared>) {
    let group = {
        let mut st = shared.state.lock().unwrap();
        if st.shutting_down {
            return;
        }
        st.shutting_down = true;
        st.broker_group.clone()
    };
    log("shutdown");
    #[cfg(windows)]
    signal_child(shared, windows::TERM);
    let deadline = Instant::now() + Duration::from_secs(5);
    let broker = group.map(|group| {
        std::thread::spawn(move || {
            group.end(deadline.saturating_duration_since(Instant::now()), log)
        })
    });
    let st = shared.state.lock().unwrap();
    let (st, timeout) = shared
        .child_exit
        .wait_timeout_while(
            st,
            deadline.saturating_duration_since(Instant::now()),
            |s| s.child.running,
        )
        .unwrap();
    drop(st);
    if timeout.timed_out() {
        log("child outlived 5 s after shutdown; KILL");
        signal_child(shared, KILL);
        let st = shared.state.lock().unwrap();
        let _ = shared
            .child_exit
            .wait_timeout_while(st, Duration::from_secs(1), |s| s.child.running);
    }
    if let Some(broker) = broker {
        let _ = broker.join();
    }
    let st = shared.state.lock().unwrap();
    for client in st.clients.values() {
        let _ = client.stream.shutdown(std::net::Shutdown::Both);
    }
    let _ = fs::remove_file(&shared.socket);
    let _ = fs::remove_file(&shared.pid_file);
    log("exit");
    std::process::exit(0);
}

fn handle_connection(shared: Arc<Shared>, stream: LocalStream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let first: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    if let Some(attach_id) = first.get("attach").and_then(Value::as_str) {
        data_connection(shared, reader, writer, attach_id.to_owned());
        return;
    }
    let mut authed = false;
    let mut owned_attach_id: Option<String> = None;
    let mut frame = first;
    loop {
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let method = frame["method"].as_str().unwrap_or("").to_owned();
        let mut params = frame.get("params").cloned().unwrap_or(json!({}));
        if method == "resize"
            && let Some(attach_id) = owned_attach_id.as_ref()
        {
            params["attachId"] = json!(attach_id);
        }
        let reply = if !authed && method != "hello" {
            rpc::error(&id, "unauthorized", "hello first")
        } else {
            match method.as_str() {
                "hello" => match hello(&shared, &params) {
                    Ok(result) => {
                        authed = true;
                        rpc::result(&id, result)
                    }
                    Err(e) => rpc::error(&id, "unauthorized", &e.to_string()),
                },
                "events" => {
                    let (tx, rx) = sync_channel(4096);
                    shared.subscribers.lock().unwrap().push(tx);
                    if rpc::write_frame(&mut writer, &rpc::result(&id, json!({"ok": true})))
                        .is_err()
                    {
                        return;
                    }
                    event_stream(writer, rx);
                    return;
                }
                "shutdown" => {
                    let _ = rpc::write_frame(&mut writer, &rpc::result(&id, json!({"ok": true})));
                    let shared = shared.clone();
                    std::thread::spawn(move || shutdown(&shared));
                    return;
                }
                _ => match dispatch(&shared, &method, &params) {
                    Ok(result) => {
                        if method == "attach" {
                            owned_attach_id = result["attachId"].as_str().map(str::to_owned);
                        }
                        rpc::result(&id, result)
                    }
                    Err(e) => {
                        let text = format!("{e:#}");
                        let (code, message) = text.split_once(": ").unwrap_or(("error", &text));
                        rpc::error(&id, code, message)
                    }
                },
            }
        };
        let refused = !authed;
        if rpc::write_frame(&mut writer, &reply).is_err() || refused {
            return;
        }
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        frame = match serde_json::from_str(&line) {
            Ok(frame) => frame,
            Err(_) => json!({"id": null, "method": ""}),
        };
    }
}

fn event_stream(mut writer: LocalStream, rx: Receiver<Value>) {
    for frame in rx {
        if rpc::write_frame(&mut writer, &frame).is_err() {
            return;
        }
    }
}

fn hello(shared: &Shared, params: &Value) -> anyhow::Result<Value> {
    let expected = fs::read_to_string(&shared.token_file)
        .with_context(|| format!("no attach token at {}", shared.token_file.display()))?;
    anyhow::ensure!(
        !expected.trim().is_empty() && params["token"].as_str() == Some(expected.trim()),
        "token mismatch"
    );
    // `overlay`: show and clear a picture over the terminal (T-18135 §2).
    let capabilities: &[&str] = if cfg!(windows) {
        &["inputIfIdle"]
    } else {
        &["inputIfIdle", "overlay"]
    };
    let st = shared.state.lock().unwrap();
    Ok(json!({
        "protocol": PROTOCOL,
        "capabilities": capabilities,
        "pid": std::process::id(),
        "child": st.child.json(),
        "size": {"cols": st.size.0, "rows": st.size.1},
    }))
}

fn dispatch(shared: &Arc<Shared>, method: &str, params: &Value) -> anyhow::Result<Value> {
    match method {
        "spawn" => spawn(shared, params),
        "input" => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(params["bytes"].as_str().unwrap_or(""))
                .context("bad_request: bytes is not base64")?;
            let if_idle_ms = match params.get("ifIdleMs") {
                None => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .context("bad_request: ifIdleMs must be a non-negative integer")?,
                ),
            };
            input(shared, &bytes, if_idle_ms)
        }
        "interrupt" => input(shared, &[0x03], None),
        "signal" => {
            let sig = platform::signal(params["signal"].as_str().unwrap_or(""))?;
            anyhow::ensure!(signal_child(shared, sig), "no_child: no running child");
            Ok(json!({"ok": true}))
        }
        "resize" => {
            let (cols, rows) = (u16_param(params, "cols")?, u16_param(params, "rows")?);
            let mut st = shared.state.lock().unwrap();
            let cell_px = cell_px_param(params, cols, rows);
            if cell_px.is_some() {
                st.cell_px = cell_px;
            }
            let attach_id = params["attachId"].as_str().unwrap_or("");
            if let Some(client) = st.clients.get_mut(attach_id) {
                client.cols = cols;
                client.rows = rows;
                if cell_px.is_some() {
                    client.cell_px = cell_px;
                }
                st.recompute_size();
            } else if let Some(pending) = st.pending.get_mut(attach_id) {
                pending.cols = cols;
                pending.rows = rows;
                if cell_px.is_some() {
                    pending.cell_px = cell_px;
                }
            } else if st.size != (cols, rows) {
                // An independent ops connection retains direct resize semantics.
                st.apply_size(cols, rows, None)?;
            }
            Ok(json!({"cols": cols, "rows": rows}))
        }
        "overlay.show" if cfg!(unix) => {
            let png = params["png"]
                .as_str()
                .context("bad_request: png is required")?;
            let overlay = Overlay::new(
                png,
                u16_param(params, "columns")?,
                u16_param(params, "rows")?,
            )?;
            let mut st = shared.state.lock().unwrap();
            let (columns, rows) = overlay.fit(&st.canvas());
            st.overlay = Some(overlay);
            st.send_with_overlay(Vec::new());
            Ok(json!({
                "viewers": if st.vt.is_some() { st.clients.len() } else { 0 },
                "columns": columns,
                "rows": rows,
                "closable": st.vt.as_ref().is_some_and(Vt::mouse_tracking),
            }))
        }
        "overlay.clear" if cfg!(unix) => {
            Ok(json!({"cleared": shared.state.lock().unwrap().clear_overlay()}))
        }
        "capture" => capture(shared, params),
        "status" => Ok(status(shared)),
        "attach" => {
            let st_size = shared.state.lock().unwrap().size;
            let cols = params["cols"]
                .as_u64()
                .map(|v| v as u16)
                .unwrap_or(st_size.0);
            let rows = params["rows"]
                .as_u64()
                .map(|v| v as u16)
                .unwrap_or(st_size.1);
            let pending = PendingAttach {
                cols,
                rows,
                read_only: params["readOnly"].as_bool().unwrap_or(false),
                remote: params["remote"].as_bool().unwrap_or(false),
                cell_px: cell_px_param(params, cols, rows),
            };
            let id = platform::random_id();
            shared
                .state
                .lock()
                .unwrap()
                .pending
                .insert(id.clone(), pending);
            Ok(json!({"attachId": id}))
        }
        _ => bail!("method_not_found: {method}"),
    }
}

fn u16_param(params: &Value, key: &str) -> anyhow::Result<u16> {
    #[cfg(windows)]
    let limit = i16::MAX as u64;
    #[cfg(unix)]
    let limit = u64::from(u16::MAX);
    params[key]
        .as_u64()
        .filter(|v| (1..=limit).contains(v))
        .map(|v| v as u16)
        .with_context(|| format!("bad_request: {key} must be a positive integer"))
}

/// Attach and resize may carry the client terminal's pixel size
/// (`xpixel`/`ypixel` from its TIOCGWINSZ); the cell size feeds the pty's
/// winsize and the responder's `CSI 16 t` reply.
fn cell_px_param(params: &Value, cols: u16, rows: u16) -> Option<(u32, u32)> {
    let x = params["xpixel"].as_u64()? as u32;
    let y = params["ypixel"].as_u64()? as u32;
    (x > 0 && y > 0).then(|| (x / u32::from(cols.max(1)), y / u32::from(rows.max(1))))
}

fn input(shared: &Shared, bytes: &[u8], if_idle_ms: Option<u64>) -> anyhow::Result<Value> {
    // Only the master lock spans a blocking write. The output drainer must
    // remain free to take state while the child makes room in its input queue.
    let (written, human_idle_ms) = {
        let mut master = shared.master.lock().unwrap();
        let human_idle_ms = master.human_idle_ms();
        if if_idle_ms
            .zip(human_idle_ms)
            .is_some_and(|(required, idle)| idle < required)
        {
            return Ok(json!({"written": 0, "humanIdleMs": human_idle_ms}));
        }
        (master.write(bytes), human_idle_ms)
    };
    anyhow::ensure!(written, "no_child: no pty");
    shared.state.lock().unwrap().bytes_in += bytes.len() as u64;
    Ok(json!({"written": bytes.len(), "humanIdleMs": human_idle_ms}))
}

fn status(shared: &Shared) -> Value {
    let human_idle_ms = shared.master.lock().unwrap().human_idle_ms();
    let st = shared.state.lock().unwrap();
    json!({
        "protocol": PROTOCOL,
        "pid": std::process::id(),
        "child": st.child.json(),
        "broker": st.broker.json(),
        "clients": {
            "total": st.clients.len(),
            "readWrite": st.read_write_clients(),
            "readOnly": st.clients.len() - st.read_write_clients(),
            "remote": st.clients.values().filter(|c| c.remote).count(),
            "focused": st.clients.values().filter(|c| !c.read_only && c.focused).count(),
            "sizes": st.clients.iter().map(|(id, c)| json!({
                "attachId": id, "cols": c.cols, "rows": c.rows,
                "readOnly": c.read_only, "remote": c.remote,
                "cellPx": c.cell_px.map(|(w, h)| json!({"w": w, "h": h})),
            })).collect::<Vec<_>>(),
        },
        "humanIdleMs": human_idle_ms,
        "responderArmed": st.read_write_clients() == 0,
        "responderAnswered": st.answered,
        "size": {"cols": st.size.0, "rows": st.size.1, "cellPx": st.cell_px.map(|(w, h)| json!({"w": w, "h": h}))},
        "bytesRelayed": {"out": st.bytes_out, "in": st.bytes_in},
        "uptimeMs": st.started.elapsed().as_millis() as u64,
    })
}

fn capture(shared: &Shared, params: &Value) -> anyhow::Result<Value> {
    let st = shared.state.lock().unwrap();
    let vt = st.vt.as_ref().context("no_child: nothing spawned yet")?;
    let scrollback = params["scrollback"].as_u64().unwrap_or(0) as usize;
    let styled = params["styled"].as_bool().unwrap_or(false);
    // `rows` aligns styled text with plain: one line per viewport row (plus
    // `scrollback`), styled row N = plain row N. Without it, styled is the
    // replay stream: whole screen, modes, pen and cursor, not a row grid.
    // `layout` names what `text` is, so a caller can tell an older hrc-pty
    // (no field, `rows` ignored) from one that honoured it.
    let (text, layout) = match (styled, params["rows"].as_bool().unwrap_or(false)) {
        (true, true) => (vt.capture_styled_rows(scrollback)?, "styled-rows"),
        (true, false) => (
            String::from_utf8_lossy(&vt.format_vt(true)?).into_owned(),
            "styled-replay",
        ),
        (false, _) => (vt.capture_plain(scrollback)?, "plain-rows"),
    };
    let (x, y) = vt.cursor();
    let (cols, rows) = vt.size();
    Ok(json!({
        "text": text,
        "layout": layout,
        "cursor": {"x": x, "y": y, "visible": vt.cursor_visible()},
        "cols": cols,
        "rows": rows,
        "screen": vt.screen().as_str(),
        "kittyPlacements": vt.kitty_snapshot().0.len(),
    }))
}

fn spawn(shared: &Arc<Shared>, params: &Value) -> anyhow::Result<Value> {
    #[cfg(windows)]
    {
        anyhow::ensure!(
            params["argv"]
                .as_array()
                .is_some_and(|a| a.iter().all(Value::is_string)),
            "bad_request: expected string argv"
        );
        for key in ["cols", "rows"] {
            if params.get(key).is_some() {
                u16_param(params, key)?;
            }
        }
    }
    let argv: Vec<String> = params["argv"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    anyhow::ensure!(!argv.is_empty(), "bad_request: argv is required");
    let env = platform::environment(shared, params)?;
    let mut st = shared.state.lock().unwrap();
    #[cfg(windows)]
    anyhow::ensure!(!st.shutting_down, "shutdown: seat closing");
    anyhow::ensure!(!st.child.running, "child_alive: a child is already running");
    let cols = params["cols"]
        .as_u64()
        .map(|v| v as u16)
        .unwrap_or(st.size.0);
    let rows = params["rows"]
        .as_u64()
        .map(|v| v as u16)
        .unwrap_or(st.size.1);
    let (mut child, terminal, reader, writer) = platform::launch(env, params, &argv, cols, rows)?;
    let pid = child.id();

    let vt = Vt::new(cols, rows)?;
    vt.enable_kitty_graphics(KITTY_STORAGE_LIMIT)?;
    shared.master.lock().unwrap().file = Some(writer);
    // A new pty and model replace the last child's (§4.2 step 6): clients
    // still showing its final screen reset, as a fresh attach would.
    if st.vt.is_some() {
        let ris: Arc<[u8]> = Arc::from(&b"\x1bc"[..]);
        for client in st.clients.values() {
            let _ = client.tx.try_send(ris.clone());
        }
    }
    if let Some(overlay) = st.overlay.as_mut() {
        overlay.owe(Owed::Send);
    }
    st.child_gen += 1;
    let generation = st.child_gen;
    st.vt = Some(vt);
    st.terminal = Some(terminal);
    st.child = ProcInfo {
        pid: Some(pid),
        running: true,
        code: None,
        signal: None,
    };
    st.responder.reset();
    st.answered.clear();
    #[cfg(unix)]
    st.apply_size(cols, rows, None)?;
    #[cfg(windows)]
    {
        st.size = (cols, rows);
    }
    drop(st);
    let out = shared.clone();
    std::thread::spawn(move || output_loop(out, reader, generation));
    let waiter = shared.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        let (code, signal) = status.map(platform::exit).unwrap_or((None, None));
        {
            let mut st = waiter.state.lock().unwrap();
            #[cfg(windows)]
            drop(st.terminal.take());
            st.child.running = false;
            st.child.code = code;
            st.child.signal = signal;
        }
        waiter.child_exit.notify_all();
        // remain-on-exit: the model, the master and every client stay (§4.6).
        waiter.emit(
            "child.exited",
            json!({"pid": pid, "code": code, "signal": signal}),
        );
    });
    Ok(json!({"pid": pid, "cols": cols, "rows": rows}))
}

/// Master → model (+ responder while detached) → every client.
fn output_loop(shared: Arc<Shared>, mut master: File, generation: u64) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match master.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk = buf[..n].to_vec();
        let replies = {
            let mut guard = shared.state.lock().unwrap();
            let st = &mut *guard;
            if st.child_gen != generation {
                break;
            }
            st.bytes_out += n as u64;
            if let Some(vt) = st.vt.as_mut() {
                vt.write(&chunk);
            }
            if let Some(overlay) = st.overlay.as_mut() {
                overlay.saw_output(&chunk);
            }
            let replies = if st.read_write_clients() == 0 {
                let live = Live {
                    #[cfg(windows)]
                    cursor: st.vt.as_ref().map(|v| v.cursor()).unwrap_or_default(),
                    kitty_flags: st
                        .vt
                        .as_ref()
                        .map(|v| v.kitty_keyboard_flags())
                        .unwrap_or(0),
                    cell_px: st.cell_px,
                };
                st.responder.scan(&chunk, &live)
            } else {
                Vec::new()
            };
            for (name, _) in &replies {
                st.answered
                    .push(json!({"query": name, "atMs": st.started.elapsed().as_millis() as u64}));
            }
            st.send_with_overlay(chunk);
            replies
        };
        for (name, reply) in replies {
            log(&format!(
                "responder answered {name}: {:?}",
                String::from_utf8_lossy(&reply)
            ));
            shared.write_master(&reply);
        }
    }
    log("pty output closed");
}

fn data_connection(
    shared: Arc<Shared>,
    mut reader: BufReader<LocalStream>,
    stream: LocalStream,
    attach_id: String,
) {
    let (tx, rx) = sync_channel::<Arc<[u8]>>(CLIENT_QUEUE);
    let read_only = {
        let mut st = shared.state.lock().unwrap();
        let Some(pending) = st.pending.remove(&attach_id) else {
            drop(st);
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        };
        let Ok(handle) = stream.try_clone() else {
            return;
        };
        if pending.cell_px.is_some() {
            st.cell_px = pending.cell_px;
        }
        st.clients.insert(
            attach_id.clone(),
            AttachedClient {
                tx: tx.clone(),
                read_only: pending.read_only,
                cols: pending.cols,
                rows: pending.rows,
                cell_px: pending.cell_px,
                remote: pending.remote,
                focused: true,
                stream: handle,
            },
        );
        // Count the new window before rendering its replay at the effective size.
        st.recompute_size();
        let canvas = st.canvas();
        let state = &mut *st;
        let prefix = match state.vt.as_ref() {
            Some(vt) => replay_prefix(vt, state.overlay.as_mut(), &canvas).unwrap_or_else(|e| {
                log(&format!("replay prefix failed: {e:#}"));
                b"\x1bc".to_vec()
            }),
            None => b"\x1bc".to_vec(),
        };
        let _ = tx.try_send(Arc::from(prefix.as_slice()));
        if !pending.read_only {
            st.responder.reset();
        }
        pending.read_only
    };
    shared.emit(
        "client.attached",
        json!({"attachId": attach_id, "readOnly": read_only}),
    );
    let Ok(mut out) = stream.try_clone() else {
        return;
    };
    std::thread::spawn(move || {
        for chunk in rx {
            if out.write_all(&chunk).is_err() {
                break;
            }
        }
        let _ = out.shutdown(std::net::Shutdown::Both);
    });
    let mut clicks = Clicks::default();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        // Read-only clients' bytes, including their terminal's own query
        // replies, never reach the child (§4.3).
        if read_only {
            continue;
        }
        let input = clicks.filter(&buf[..n], |col, row| {
            let mut st = shared.state.lock().unwrap();
            match st.overlay.as_ref().and_then(|o| o.hit(col, row)) {
                Some(Hit::Close) => st.clear_overlay(),
                Some(Hit::Picture) => true,
                None => false,
            }
        });
        if input.is_empty() {
            continue;
        }
        let written = {
            let mut master = shared.master.lock().unwrap();
            if is_human_input(&input) {
                master.last_human_input = Some(Instant::now());
            }
            master.write(&input)
        };
        let mut st = shared.state.lock().unwrap();
        if let Some(focused) = focus_report(&input)
            && let Some(client) = st.clients.get_mut(&attach_id)
        {
            client.focused = focused;
        }
        if written {
            st.bytes_in += input.len() as u64;
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let removed = {
        let mut st = shared.state.lock().unwrap();
        let removed = st.clients.remove(&attach_id).is_some();
        if removed {
            st.recompute_size();
        }
        removed
    };
    if removed {
        shared.emit(
            "client.detached",
            json!({"attachId": attach_id, "readOnly": read_only}),
        );
    }
}

/// Only complete replies from the frozen terminal-noise list, and complete SGR
/// mouse reports, are ignored. Unknown or split sequences count as keys; no
/// state spans relay reads.
fn is_human_input(mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        if bytes.starts_with(b"\x1b[") {
            let Some(end) = bytes[2..]
                .iter()
                .position(|b| (0x40..=0x7e).contains(b))
                .map(|n| n + 2)
            else {
                return true;
            };
            let params = &bytes[2..end];
            let numbers = |p: &[u8]| {
                !p.is_empty()
                    && p.split(|b| *b == b';')
                        .all(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
            };
            let reply = match bytes[end] {
                b'I' | b'O' => params.is_empty(),
                // SGR mouse (`?1006h`): the gate is keystroke idle time, and
                // Claude's `?1003h` reports every pointer motion over the leaf.
                b'M' | b'm' => {
                    params.starts_with(b"<")
                        && numbers(&params[1..])
                        && params.split(|b| *b == b';').count() == 3
                }
                b'R' => numbers(params) && params.split(|b| *b == b';').count() == 2,
                b'c' => matches!(params.first(), Some(b'?' | b'>')) && numbers(&params[1..]),
                b'y' => {
                    params.starts_with(b"?")
                        && params.ends_with(b"$")
                        && numbers(&params[1..params.len() - 1])
                }
                b'u' => {
                    params.starts_with(b"?")
                        && !params[1..].is_empty()
                        && params[1..].iter().all(u8::is_ascii_digit)
                }
                _ => false,
            };
            if !reply {
                return true;
            }
            bytes = &bytes[end + 1..];
        } else if bytes.starts_with(b"\x1b]") {
            let Some(end) = bytes[2..]
                .iter()
                .position(|b| *b == 7 || *b == 0x1b)
                .map(|n| n + 2)
            else {
                return true;
            };
            let body = &bytes[2..end];
            if !(body.starts_with(b"10;") || body.starts_with(b"11;") || body.starts_with(b"4;")) {
                return true;
            }
            let skip = if bytes[end] == 7 {
                1
            } else if bytes.get(end + 1) == Some(&b'\\') {
                2
            } else {
                return true;
            };
            bytes = &bytes[end + skip..];
        } else {
            return true;
        }
    }
    false
}

/// The last focus report in one read (`CSI I` focused, `CSI O` not). The bytes
/// still reach the child; a report split across two reads is not seen.
fn focus_report(bytes: &[u8]) -> Option<bool> {
    bytes.windows(3).rev().find_map(|w| match w {
        b"\x1b[I" => Some(true),
        b"\x1b[O" => Some(false),
        _ => None,
    })
}

/// §4.3 step 2, in the REV 4/5 order: reset + sync start; modes; content;
/// retained Kitty graphics and the picture over them; cursor, sync end,
/// continuation.
fn replay_prefix(
    vt: &Vt,
    overlay: Option<&mut Overlay>,
    canvas: &Canvas,
) -> anyhow::Result<Vec<u8>> {
    let mut out = b"\x1bc\x1b[?2026h".to_vec();
    // The formatter writes modes (incl. ?1049h on the alternate screen),
    // keyboard state, scroll region and tabstops before the content.
    out.extend(vt.format_vt(false)?);
    let (placements, images) = vt.kitty_snapshot();
    out.extend(kitty_replay(&placements, &images));
    if let Some(overlay) = overlay {
        out.extend(overlay.draw(Owed::Send, canvas, vt.mouse_tracking()));
    }
    let (x, y) = vt.cursor();
    out.extend(format!("\x1b[{};{}H", y + 1, x + 1).into_bytes());
    out.extend_from_slice(if vt.cursor_visible() {
        b"\x1b[?25h"
    } else {
        b"\x1b[?25l"
    });
    out.extend_from_slice(b"\x1b[?2026l");
    out.extend(vt.continuation());
    Ok(out)
}

/// Kitty transmit + placement commands that rebuild what the model holds.
/// `q=2` keeps the client terminal from answering into the child's input.
pub(crate) fn kitty_replay(placements: &[KittyPlacement], images: &[KittyImage]) -> Vec<u8> {
    let mut out = Vec::new();
    let b64 = base64::engine::general_purpose::STANDARD;
    for image in images {
        let encoded = b64.encode(&image.pixels);
        let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(4096).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let more = u8::from(i + 1 < chunks.len());
            if i == 0 {
                out.extend(
                    format!(
                        "\x1b_Ga=t,f={},s={},v={},i={},q=2,m={more};",
                        image.format, image.width, image.height, image.id
                    )
                    .into_bytes(),
                );
            } else {
                out.extend(format!("\x1b_Gm={more},q=2;").into_bytes());
            }
            out.extend_from_slice(chunk);
            out.extend_from_slice(b"\x1b\\");
        }
    }
    for p in placements {
        if !images.iter().any(|i| i.id == p.image_id) {
            continue;
        }
        let mut keys = format!("a=p,i={}", p.image_id);
        if p.placement_id != 0 {
            keys.push_str(&format!(",p={}", p.placement_id));
        }
        if p.columns != 0 {
            keys.push_str(&format!(",c={}", p.columns));
        }
        if p.rows != 0 {
            keys.push_str(&format!(",r={}", p.rows));
        }
        if p.is_virtual {
            // REV 5: the placeholder cells the formatter wrote carry its
            // location; no cursor move.
            out.extend(format!("\x1b_G{keys},U=1,q=2\x1b\\").into_bytes());
            continue;
        }
        if p.col < 0 || p.row < 0 {
            continue;
        }
        let [sx, sy, sw, sh] = p.source;
        for (k, v) in [
            ("x", sx),
            ("y", sy),
            ("w", sw),
            ("h", sh),
            ("X", p.x_offset),
            ("Y", p.y_offset),
        ] {
            if v != 0 {
                keys.push_str(&format!(",{k}={v}"));
            }
        }
        if p.z != 0 {
            keys.push_str(&format!(",z={}", p.z));
        }
        out.extend(
            format!(
                "\x1b[{};{}H\x1b_G{keys},C=1,q=2\x1b\\",
                p.row + 1,
                p.col + 1
            )
            .into_bytes(),
        );
    }
    out
}

#[cfg(all(test, unix))]
mod human_input_tests {
    use super::*;
    use std::os::fd::OwnedFd;

    fn shared_with_master(writer: LocalStream) -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(State {
                vt: None,
                terminal: None,
                child: ProcInfo::default(),
                child_gen: 0,
                broker: ProcInfo::default(),
                broker_group: None,
                size: (80, 24),
                cell_px: None,
                clients: HashMap::new(),
                pending: HashMap::new(),
                responder: Responder::load(RECORDED).unwrap(),
                overlay: None,
                erase_overlay: false,
                answered: vec![],
                bytes_out: 0,
                bytes_in: 0,
                started: Instant::now(),
                shutting_down: false,
            }),
            child_exit: Condvar::new(),
            master: Mutex::new(Master {
                file: Some(File::from(OwnedFd::from(writer))),
                last_human_input: None,
            }),
            subscribers: Mutex::new(vec![]),
            socket: PathBuf::new(),
            pid_file: PathBuf::new(),
            token_file: PathBuf::new(),
        })
    }

    #[test]
    fn only_complete_listed_terminal_replies_are_noise() {
        let noise: &[&[u8]] = &[
            b"",
            b"\x1b[I\x1b[O",
            b"\x1b[12;34R",
            b"\x1b[?1;2c",
            b"\x1b[>0;95;0c",
            b"\x1b[?2004;1$y",
            b"\x1b[?7u",
            b"\x1b]10;rgb:ffff/ffff/ffff\x07",
            b"\x1b]11;rgb:0000/0000/0000\x1b\\",
            b"\x1b]4;0;rgb:0000/0000/0000\x07\x1b[I",
            // SGR mouse reports (Claude enables ?1003h): motion, press, release, wheel.
            b"\x1b[<35;10;5M",
            b"\x1b[<0;2;3M\x1b[<0;2;3m",
            b"\x1b[<64;5;5M",
            b"\x1b[I\x1b[<35;1;1M\x1b[<35;2;1M",
        ];
        for bytes in noise {
            assert!(!is_human_input(bytes), "{bytes:?}");
        }
        let human: &[&[u8]] = &[
            b"a",
            b"\r",
            b"\x1b[A",
            b"\x1b[<35;1;1Ma",
            b"\x1b[<35;1;",
            b"\x1b[<35;1M",
            b"\x1b[200~paste\x1b[201~",
            b"\x1b[Ia",
            b"\x1b[12;",
            b"34R",
            b"\x1b]10;rgb:ffff",
            b"\x1b[1u",
        ];
        for bytes in human {
            assert!(is_human_input(bytes), "{bytes:?}");
        }
    }

    #[test]
    fn conditional_write_refuses_without_writing_and_does_not_stamp() {
        let (writer, mut reader) = LocalStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let shared = shared_with_master(writer);
        assert_eq!(
            input(&shared, b"first", Some(3000)).unwrap(),
            json!({"written":5,"humanIdleMs":null})
        );
        let mut buf = [0; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 5);
        shared.master.lock().unwrap().last_human_input = Some(Instant::now());
        assert_eq!(input(&shared, b"held", Some(3000)).unwrap()["written"], 0);
        assert_eq!(
            reader.read(&mut buf).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let stamp = Instant::now() - Duration::from_secs(31);
        shared.master.lock().unwrap().last_human_input = Some(stamp);
        assert_eq!(input(&shared, b"draft", Some(30000)).unwrap()["written"], 5);
        assert_eq!(reader.read(&mut buf).unwrap(), 5);
        assert_eq!(shared.master.lock().unwrap().last_human_input, Some(stamp));
        assert!(status(&shared)["humanIdleMs"].as_u64().unwrap() >= 31000);
        assert_eq!(input(&shared, b"enter", None).unwrap()["written"], 5);
    }

    #[test]
    fn blocked_pty_write_does_not_hold_output_state() {
        let (writer, mut reader) = LocalStream::pair().unwrap();
        let shared = shared_with_master(writer);
        let writing = shared.clone();
        let worker = std::thread::spawn(move || input(&writing, &vec![b'x'; 1024 * 1024], None));
        // Receiving the first byte proves the write has entered the kernel.
        // The unread megabyte keeps it blocked, just like a full PTY queue.
        let mut first = [0];
        reader.read_exact(&mut first).unwrap();
        let output_state_available = shared.state.try_lock().is_ok();
        // Always release the writer before asserting, including on the red run.
        reader.read_exact(&mut vec![0; 1024 * 1024 - 1]).unwrap();
        worker.join().unwrap().unwrap();
        assert!(
            output_state_available,
            "a blocking input write held the output drainer's state lock"
        );
    }
}
