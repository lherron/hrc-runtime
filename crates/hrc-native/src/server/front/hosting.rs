//! Role-aware owner boot and teardown. The front stays writer-free.
use super::*;
#[cfg(unix)]
use std::fs;
use std::future::IntoFuture;
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
#[cfg(windows)]
#[path = "hosting/windows.rs"]
mod windows;
#[cfg(windows)]
use windows::shutdown_signal;

#[cfg(unix)]
fn shutdown_signal() -> Result<impl Future<Output = String>> {
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! { _ = int.recv()=>"SIGINT".into(), _ = term.recv()=>"SIGTERM".into() }
    })
}

pub(super) fn startup_phase(phase: &str, started: Instant) {
    stderr_json(
        "info",
        "server",
        "server.startup.phase",
        json!({"phase":phase,"pid":std::process::id(),"durationMs":started.elapsed().as_secs_f64()*1000.0}),
    );
}

/// Boot the peer listeners, then reconcile ownership before arming background work.
async fn start_owner_services(server: &Shared) -> Result<()> {
    let listeners_started = Instant::now();
    // F0's registry listener: bound before serving, so a bad bind refuses boot.
    if !server.front
        && let Some(bind) = server.federation.config.registry_bind.clone()
    {
        federation::registry_listener::start(server.clone(), &bind).await?;
    }
    if !server.front
        && let Some(bind) = server.federation.config.peer_listener_bind.clone()
    {
        federation::peer_listener::start(server.clone(), &bind).await?;
    }
    startup_phase("peer_listeners", listeners_started);
    // The front controls no brokers; Bun behind it owns execution.
    if !server.front {
        let lifecycle_started = Instant::now();
        publication::start(server)?;
        lifecycle::rows::boot(server)?;
        lifecycle::credentials::start(server)?;
        self_restart::start(server);
        startup_phase("owner_lifecycle", lifecycle_started);
        startup::reconcile(server).await?;
        let background_started = Instant::now();
        // Bun reconciles before its server (and finalizers) exist. Started
        // earlier, the pump wakes on every startup commit and rescans
        // messages under the store mutex the next row is waiting for.
        handoff::start(server);
        retained::start(server);
        recovery::start(server);
        participants::resume(server)?;
        participants::home::start(server);
        sweeps::start(server);
        first_turn::start(server);
        federation::history::start(server);
        reconcile::start(server);
        startup::start_gc(server);
        sweeps::start_retention(server);
        ledger_prune::start(server);
        federation::start_seat_kind_refresh(server);
        transcript::start(server);
        let prior = server.lifecycle.admission.snapshot();
        if prior["state"] == "closed" {
            server
                .lifecycle
                .admission
                .reopen(None)
                .map_err(|e| anyhow::anyhow!(e.message))?;
            stderr_json(
                "info",
                "server",
                "server.turn_admission.reopened_after_warmup",
                json!({"operationId":prior["operationId"],"requestedBy":prior["requestedBy"],"closedAt":prior["closedAt"]}),
            );
        }
        startup_phase("owner_background_services", background_started);
    }
    Ok(())
}

/// Panics become one L2 `server.panic` line on stderr.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()));
        stderr_json(
            "error",
            "server",
            "server.panic",
            json!({"message":message,"location":location}),
        );
    }));
}

/// Boot migration under the store lock. A failure leaves the store at the set
/// it had, so the previous release still admits it; the daemon exits unbound.
fn migrate_store(db: &std::path::Path) -> Result<hrc_store::migrate::StoreOwner> {
    use hrc_store::migrate::{self, Actor, MigrateError, Outcome};
    let starting = |pending: &[&str]| {
        stderr_json(
            "info",
            "server",
            "store.migrating",
            json!({"path":db,"pending":pending}),
        );
    };
    match migrate::own_and_migrate(db, migrate::FORWARD, &Actor::current(), starting) {
        Ok((owner, outcome)) => {
            match outcome {
                Outcome::Created { forward } => stderr_json(
                    "info",
                    "server",
                    "store.created",
                    json!({"path":db,"baseline":migrate::BASELINE_HEAD,"forward":forward}),
                ),
                Outcome::Upgraded { applied } => stderr_json(
                    "info",
                    "server",
                    "store.migrated",
                    json!({"path":db,"applied":applied}),
                ),
                Outcome::Current => {}
            }
            Ok(owner)
        }
        Err(error) => {
            if let Some(MigrateError::Failed { id, error }) = error.downcast_ref() {
                stderr_json(
                    "error",
                    "server",
                    "store.migration_failed",
                    json!({"path":db,"id":id,"error":error}),
                );
            }
            Err(error)
        }
    }
}

async fn bind_main_socket(
    runtime: &std::path::Path,
    front: bool,
) -> Result<(Owner, UnixListener, impl Future<Output = String> + use<>)> {
    let owner = if front {
        Owner::acquire_front(runtime)?
    } else {
        Owner::acquire(runtime).await?
    };
    // Claim the signals before the socket exists: a SIGTERM that races boot
    // is held until serving starts, then shuts down gracefully.
    let signals = shutdown_signal()?;
    let listener = UnixListener::bind(&owner.socket)?;
    // This mode is the socket's only authentication.
    #[cfg(unix)]
    fs::set_permissions(&owner.socket, hrc_platform::permissions(0o600))?;
    Ok((owner, listener, signals))
}

/// The HTTP server's accept loop over the local socket.
struct Listener(UnixListener);
impl axum::serve::Listener for Listener {
    type Io = cardo_local_tokio::LocalStream;
    type Addr = ();
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok(stream) => return (stream, ()),
                Err(e) => {
                    stderr_json(
                        "warn",
                        "server",
                        "server.accept_failed",
                        json!({"error":e.to_string()}),
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }
    fn local_addr(&self) -> std::io::Result<()> {
        Ok(())
    }
}

fn roots() -> Result<(PathBuf, PathBuf)> {
    let home = hrc_common::home().context("HOME is required")?;
    let runtime = runtime_root()?;
    let state = PathBuf::from(
        env::var("HRC_STATE_DIR").unwrap_or_else(|_| format!("{home}/praesidium/var/state/hrc")),
    );
    #[cfg(windows)]
    {
        for path in [&runtime, &state] {
            hrc_platform::check_profile_root(path, std::path::Path::new(&home))?;
        }
        hrc_platform::check_socket_path(&runtime.join("hrc.sock"))?;
    }
    Ok((runtime, state))
}

pub async fn serve(role: Role) -> Result<i32> {
    let boot_started = Instant::now();
    install_panic_hook();
    #[cfg(unix)]
    if let Some((before, target)) = hrc_platform::raise_open_file_limit() {
        stderr_json(
            "info",
            "server",
            "server.nofile_raised",
            json!({"from":before,"to":target}),
        );
    }
    let started_at = timestamp();
    let release = release::Release::capture(&started_at)?;
    let (runtime, state) = roots()?;
    // The owner takes the store lock, then migrates, before any socket or
    // runtime-dir ownership file exists (T-12840 §3). The lock is held for the
    // process lifetime. The front never writes: a read-only handle makes that
    // structural.
    let front = role.is_front();
    let db = state.join("state.sqlite");
    let store_started = Instant::now();
    let _store_owner = if front {
        None
    } else {
        Some(migrate_store(&db)?)
    };
    let mut store = if front {
        Store::open_readonly(&db)?
    } else {
        Store::open(&db)?
    };
    if !front {
        turns::early_steer::record_interrupted(&store.sqlite, &started_at)?;
    }
    let checkpoint = if front {
        None
    } else {
        Some(checkpoint::State::install(&mut store, &db)?)
    };
    let event_head = Mutex::new(events::HeadReader::open(&db)?);
    startup_phase("store_open", store_started);
    let bind_started = Instant::now();
    // Node identity resolves before ownership: a malformed federation config
    // refuses loudly rather than letting the daemon come up as the wrong node.
    let federation = federation::Node::new(
        hrc_common::federation::load_config(&state.to_string_lossy())
            .map_err(anyhow::Error::msg)?,
        &state,
        front,
    )?;
    let command_targets = command_runs::load_targets()?;
    let (owner, listener, signals) = bind_main_socket(&runtime, front).await?;
    startup_phase("main_socket_bind", bind_started);
    let state_started = Instant::now();
    let accounting = accounting::Accounting::new();
    if !front {
        statement_telemetry::install(&mut store, accounting.clone())?;
    }
    let continuity_generation = federation::policy::track_continuities(&mut store)?;
    let writer = accounting.writer(state.clone());
    let (stop_writer, writer_stopped) = tokio::sync::oneshot::channel::<()>();
    let writer_task = tokio::spawn(writer.run(writer_stopped));
    let server = Arc::new(Server::new(
        store_lock::StoreLock::new(store),
        store_lock::ServerInit {
            command_targets,
            accounting,
            event_head,
            continuity_generation,
            checkpoint,
            runtime,
            federation,
            front,
            state,
            release,
            started_at,
        },
    ));
    if !front {
        checkpoint::start(&server);
        store_lock::clear_stale_pressure(&server).await?;
    }
    store_lock::start_accounting(&server);
    status_runtime::start(&server);
    startup_phase("server_state", state_started);
    start_owner_services(&server).await?;
    let kernel_started = Instant::now();
    // §8.1 item 5: the owner's kernel, after the store and before the listener
    // accepts. A front starts none; a failed start is logged, never fatal.
    let kernel = if server.front {
        None
    } else {
        kernel::start(&server).await
    };
    if !server.front {
        startup_phase("kernel", kernel_started);
    }
    let role = if server.front { "front" } else { "native" };
    let owned = server.clone();
    let closing = server.clone();
    let final_owner = server.clone();
    let listening = Instant::now();
    let app = Router::new()
        .fallback(dispatch)
        .layer(axum::Extension(accounting::ListeningSince(listening)))
        .with_state(server);
    stderr_json(
        "info",
        "server",
        "server.listening",
        json!({"pid":std::process::id(),"socketPath":owner.socket,"owner":"rusthrc","role":role,"startupDurationMs":listening.duration_since(boot_started).as_secs_f64()*1000.0}),
    );
    let (shutdown_started, mut shutdown_began) = tokio::sync::oneshot::channel();
    let serving = axum::serve(
        accounting::ObservedListener(Listener(listener)),
        accounting::observe_writes(app),
    )
        .with_graceful_shutdown(async move {
            let mut requested = owned.lifecycle.requested.subscribe();
            let (reason, grant) = tokio::select! {
                _ = stdin_closed() => ("stdin_closed".into(),owned.lifecycle.pending_grant.lock().unwrap().clone()),
                reason = signals => (reason, owned.lifecycle.pending_grant.lock().unwrap().clone()),
                grant = async {
                    loop {
                        if let Some(grant) = requested.borrow_and_update().clone() { break grant; }
                        if requested.changed().await.is_err() { std::future::pending::<()>().await; }
                    }
                } => (format!("lifecycle:{}",grant["action"].as_str().unwrap()),Some(grant)),
            };
            let deadline = (!owned.front).then(lifecycle::shutdown::Deadline::start);
            let _ = shutdown_started.send(deadline);
            let mut attribution = json!({"reason":reason,"grant":grant});
            if attribution["grant"].is_null() { attribution["ungranted"] = true.into(); }
            *owned.lifecycle.shutdown_attribution.lock().unwrap() = Some(attribution.clone());
            if !owned.front && let Err(error) = lifecycle::rows::begin_shutdown(&owned,&attribution) {
                stderr_json("error","server","server.lifecycle_shutdown_record_failed",json!({"error":error.to_string()}));
            }
            // Stop projecting before the store closes; brokers keep their ledgers.
            owned
                .controller
                .shutting_down
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // Followers woken by the shutdown row above may have checked the
            // flag before this store; wake them again so they see it now,
            // inside the drain budget, not at their next keepalive.
            owned.ledger_committed();
        })
        .into_future();
    tokio::pin!(serving);
    // Graceful Axum serving includes in-flight handlers and response bodies.
    // Native stop gives them Bun's 3s budget, then withholds clean attestation.
    let (deadline, already_drained) = tokio::select! {
        biased;
        deadline = &mut shutdown_began => (deadline.context("listener exited before shutdown began")?, false),
        result = &mut serving => {
            result?;
            (shutdown_began.await.context("listener stopped without lifecycle shutdown")?, true)
        },
    };
    // HTTP 101 responses have drained already, but their upgraded tasks have not.
    seat_streams::drain(&closing).await;
    if let Some(deadline) = deadline {
        let drained = already_drained
            || match tokio::time::timeout(lifecycle::shutdown::REQUEST_DRAIN, &mut serving).await {
                Ok(result) => {
                    result?;
                    true
                }
                Err(_) => false,
            };
        lifecycle::shutdown::finish(
            &closing,
            &owner,
            &deadline,
            drained,
            kernel,
            stop_writer,
            writer_task,
        )
        .await?;
    } else {
        // The front's shutdown stays writer-free. A forwarded follow (kernel,
        // ACP, subscribers) never ends on its own, so an unbounded drain held
        // SIGTERM until launchd's SIGKILL. Give in-flight requests the same
        // drain budget as the owner; exiting closes what is still streaming.
        if !already_drained {
            match tokio::time::timeout(lifecycle::shutdown::REQUEST_DRAIN, &mut serving).await {
                Ok(result) => result?,
                Err(_) => stderr_json(
                    "warn",
                    "server",
                    "server.front.drain_timeout",
                    json!({"drainMs":lifecycle::shutdown::REQUEST_DRAIN.as_millis()}),
                ),
            }
        }
        let _ = stop_writer.send(());
        writer_task.await?;
    }
    // No child kills or broker disposal: the owner can be replaced by Bun.
    drop(owner);
    finish_restart(&final_owner)
}

fn finish_restart(final_owner: &Server) -> Result<i32> {
    let restart = !final_owner.front
        && final_owner
            .lifecycle
            .shutdown_attribution
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|a| a["grant"]["action"] == "restart");
    if restart && !crate::keeper::managed() {
        if lifecycle::actuation::systemd_managed() {
            return Ok(lifecycle::actuation::SYSTEMD_RESTART_STATUS);
        }
        if lifecycle::actuation::job_label().is_none() {
            lifecycle::actuation::successor(final_owner)?;
        }
    }
    Ok(0)
}

async fn stdin_closed() {
    if !env::args_os().any(|arg| arg == "--shutdown-on-stdin-close") {
        return std::future::pending::<()>().await;
    }
    // A blocking runtime task would keep Tokio alive on a signal-driven exit.
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = tx.send(());
    });
    let _ = rx.await;
    drop(crate::keeper::ACK.lock().await);
}
