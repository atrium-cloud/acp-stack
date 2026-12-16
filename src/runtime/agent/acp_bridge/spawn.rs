//! Agent process launch: command resolution, child setup, ACP handler
//! registration, and the `initialize` handshake that produces a live
//! [`AcpBridge`].

use agent_client_protocol::v1::schema::CLIENT_METHOD_NAMES;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

use crate::runtime::agent::launch_env_overlay::read_launch_env_overlay;
use crate::runtime::mediation::commands::process::exit_signal;

use super::*;

/// Exit-reporting handles shared by the connection task and the child exit
/// watcher.
#[derive(Clone)]
struct ExitReporter {
    tx: watch::Sender<Option<AcpBridgeExit>>,
    planned_shutdown: Arc<AtomicBool>,
    pid: Option<u32>,
}

/// The connection task plus the endpoints the spawning path keeps.
struct ConnectionTask {
    task: JoinHandle<()>,
    connection_rx: oneshot::Receiver<InitializeOutcome>,
    shutdown_tx: oneshot::Sender<()>,
    notification_queue: SessionNotificationSender,
}

/// A launched agent process with its stdio taken.
struct SpawnedChild {
    child: Child,
    cgroup: Option<crate::runtime::sandbox::WorkloadCgroup>,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
}

type InitializeOutcome = std::result::Result<(InitializeResponse, ConnectionTo<Agent>), String>;

/// Ids named on every log line about this agent's client-side request handling.
struct HandlerLabels {
    agent_id: String,
    target_id: Option<String>,
}

impl HandlerLabels {
    /// Adapters often swallow a failed client request, so the daemon log is the only place the
    /// error the bridge answered with stays visible.
    fn log_error_answer(
        &self,
        method: &'static str,
        session_id: &str,
        error: &agent_client_protocol::Error,
    ) {
        tracing::warn!(
            error = %crate::error::report(error),
            agent_id = %self.agent_id,
            target_id = self.target_id.as_deref(),
            session_id,
            method,
            "answered an agent request with an error",
        );
    }
}

impl AcpBridge {
    /// Spawn `[agent].command` and complete the ACP `initialize` handshake.
    /// The command path resolves before `env_clear()`, so only managed runtime
    /// context and explicitly resolved secrets ever reach the child.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        home: &Path,
        agent: &AgentConfig,
        env: HashMap<String, String>,
        cwd: PathBuf,
        sink: Arc<dyn SessionEventSink>,
        permissions: AcpPermissionPolicy,
        sandbox: &crate::runtime::sandbox::SandboxProfile,
        shell: &str,
        network_provider: Option<&crate::extensions::NetworkProviderExtension>,
        command_log: Option<TerminalCommandLog>,
        target_id: Option<&str>,
    ) -> Result<Self> {
        wait_for_managed_node(home).await;
        // Opened before anything is spawned, so a failure leaves no child to reap.
        let fs_anchor = crate::workload_fs::Anchor::open_with(
            &cwd,
            crate::workload_fs::LinkPolicy::Follow { contained: true },
        )
        .map_err(|error| StackError::AgentSpawnFailed {
            source: std::io::Error::other(format!(
                "agent cwd `{}` could not be opened: {error}",
                cwd.display()
            )),
        })?;
        let fs_context = Arc::new(AcpFsContext {
            anchor: Arc::new(fs_anchor),
            cwd: cwd.clone(),
            sandbox: sandbox.clone(),
            state: command_log.as_ref().map(|log| log.state.clone()),
            sink: sink.clone(),
        });
        let mut env = build_agent_process_env(agent, home, env)?;
        // Read at each spawn, so a crash restart takes the overlay a client set since. An
        // unreadable one degrades to none until a client sets it again.
        let launch_env_overlay = read_launch_env_overlay(home).unwrap_or_else(|error| {
            tracing::warn!(
                error = %crate::error::report(&error),
                "launch-env overlay is unreadable; spawning the agent without it"
            );
            Default::default()
        });
        let launch_env_overlay_names = launch_env_overlay.keys().cloned().collect();
        env.extend(launch_env_overlay);
        // Resolved here rather than in the start request, so a crash restart reads current refs.
        crate::extensions::managed_state::layer_environment(&mut env, home)?;
        sandbox.layer_workload_env(&mut env);
        // Last write wins, so the namespace owner's declaration overrides both
        // `[agent].env` and the runtime-managed rewrites above it.
        crate::extensions::apply_workload_env(&mut env, network_provider);
        let wrapped = wrap_agent_command(agent, &cwd, sandbox, network_provider, home)?;
        let command = build_agent_command(&wrapped, &cwd, &env, home, sandbox);
        let SpawnedChild {
            mut child,
            cgroup,
            stdin,
            stdout,
            stderr,
        } = spawn_agent_child(command, &wrapped, sandbox, network_provider)?;
        // Started before initialize, so an adapter that writes a lot while starting never
        // blocks on a full pipe.
        let stderr = agent_stderr::StderrCapture::start(
            stderr,
            agent_stderr::StderrLabels {
                agent_id: agent.id.clone(),
                target_id: target_id.map(str::to_owned),
                pid: child.id(),
            },
        );

        let (exit_tx, exit_rx) = watch::channel(None);
        let exit = ExitReporter {
            tx: exit_tx,
            planned_shutdown: Arc::new(AtomicBool::new(false)),
            pid: child.id(),
        };

        let notification_drain = Arc::new(NotificationDrain::default());
        let terminals = Arc::new(TerminalRegistry::default());
        let terminal_context = Arc::new(TerminalHandlerContext {
            registry: Arc::clone(&terminals),
            workspace_root: cwd.clone(),
            home: home.to_path_buf(),
            sandbox: sandbox.clone(),
            shell: shell.to_owned(),
            network_provider: network_provider.cloned(),
            command_log,
            sink: sink.clone(),
        });

        let ConnectionTask {
            task,
            connection_rx,
            shutdown_tx,
            notification_queue,
        } = spawn_connection_task(
            stdin,
            stdout,
            permissions,
            sink.clone(),
            Arc::clone(&notification_drain),
            terminal_context,
            fs_context,
            exit.clone(),
            crate::runtime::agent::acp_trace::TraceLabels {
                agent_id: agent.id.clone(),
                target_id: target_id.map(str::to_owned),
            },
        );

        let (capabilities, connection, task) =
            complete_initialize(&mut child, cgroup.as_ref(), task, connection_rx, &stderr).await?;

        let child = Arc::new(TokioMutex::new(Some(child)));
        spawn_child_exit_watcher(Arc::clone(&child), exit.clone());

        Ok(Self {
            agent_id: agent.id.clone(),
            target_id: target_id.map(str::to_owned),
            stderr,
            child,
            cgroup,
            capabilities,
            connection: TokioMutex::new(Some(connection)),
            shutdown_tx: TokioMutex::new(Some(shutdown_tx)),
            connection_task: TokioMutex::new(Some(task)),
            planned_shutdown: exit.planned_shutdown,
            exit_rx,
            spawn_pid: exit.pid,
            sink,
            notification_drain,
            notification_queue,
            terminals,
            attached_sessions: TokioMutex::new(HashSet::new()),
            attaching_sessions: Mutex::default(),
            launch_env_overlay_names,
        })
    }
}

/// Wait out an in-flight managed Node.js install, so a Node-script agent never starts on whatever
/// host Node precedes it. Never installs: a missing runtime is logged and the spawn proceeds.
async fn wait_for_managed_node(home: &Path) {
    let home = home.to_path_buf();
    match tokio::task::spawn_blocking(move || crate::runtime::node_runtime::wait_ready(&home)).await
    {
        Ok(crate::runtime::node_runtime::NodeRuntimeStatus::NotReady) => {
            tracing::warn!(
                "managed Node.js is not installed; the agent starts with any host Node.js on PATH"
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "managed Node.js readiness check did not complete"),
    }
}

/// Resolve `[agent].command` on the managed PATH and apply the sandbox wrapper.
fn wrap_agent_command(
    agent: &AgentConfig,
    cwd: &Path,
    sandbox: &crate::runtime::sandbox::SandboxProfile,
    network_provider: Option<&crate::extensions::NetworkProviderExtension>,
    home: &Path,
) -> Result<crate::runtime::sandbox::WrappedCommand> {
    let command_path = resolve_command_path(&agent.command, home).ok_or_else(|| {
        StackError::AgentInitializeFailed {
            reason: format!("agent command `{}` not found on PATH", agent.command),
        }
    })?;
    crate::runtime::sandbox::wrap(
        sandbox,
        network_provider,
        &command_path,
        &agent.args,
        home,
        cwd,
    )
}

fn build_agent_command(
    wrapped: &crate::runtime::sandbox::WrappedCommand,
    cwd: &Path,
    env: &HashMap<String, String>,
    home: &Path,
    sandbox: &crate::runtime::sandbox::SandboxProfile,
) -> Command {
    let mut command = Command::new(&wrapped.program);
    command
        .args(&wrapped.args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        // stderr is the agent's diagnostic channel; the bridge reads it into the
        // redacted daemon log rather than letting raw output reach the daemon's stderr.
        .stderr(std::process::Stdio::piped())
        .env_clear();
    // Runtime context is deliberately narrow: managed PATH for
    // registry-installed harnesses, HOME for agent config/cache directories.
    // Both derive from the caller's boot-time home, never the process env at
    // spawn time; HOME is the workload identity's own when one is declared.
    let managed_path = workload_process_path(home, sandbox);
    if let Some(path) = sandbox
        .prepended_workload_path(|| managed_path.clone())
        .or(managed_path)
    {
        command.env("PATH", path);
    }
    command.env("HOME", sandbox.workload_home(home));
    for (name, value) in env {
        if matches!(name.as_str(), "PATH" | "HOME") {
            tracing::warn!(
                name = %name,
                "refusing to inject `{name}` from `[agent].env` into agent process: reserved",
            );
            continue;
        }
        command.env(name, value);
    }
    // Fresh process group so SIGTERM-during-shutdown also reaches MCP/tool
    // grandchildren the agent forks.
    #[cfg(unix)]
    command.process_group(0);
    command.kill_on_drop(true);
    command
}

fn spawn_agent_child(
    mut command: Command,
    wrapped: &crate::runtime::sandbox::WrappedCommand,
    sandbox: &crate::runtime::sandbox::SandboxProfile,
    network_provider: Option<&crate::extensions::NetworkProviderExtension>,
) -> Result<SpawnedChild> {
    let cgroup = crate::runtime::sandbox::prepare_workload_spawn(sandbox, &mut command)
        .map_err(|source| StackError::AgentSpawnFailed { source })?;
    // Network-isolated spawns get the daemon's stderr at the supervisor's
    // diagnostic fd; a no-op for every other mode.
    #[cfg(unix)]
    let diag_handle = crate::runtime::sandbox::wire_supervise_diag_fd(
        &sandbox.config,
        network_provider,
        &mut command,
        &wrapped.args,
    )
    .map_err(|source| StackError::AgentSpawnFailed { source })?;

    let spawn_result = command.spawn();
    #[cfg(unix)]
    drop(diag_handle);
    let mut child = spawn_result.map_err(|source| StackError::AgentSpawnFailed { source })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| StackError::AgentInitializeFailed {
            reason: "agent stdin was not piped".to_owned(),
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| StackError::AgentInitializeFailed {
            reason: "agent stdout was not piped".to_owned(),
        })?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| StackError::AgentInitializeFailed {
            reason: "agent stderr was not piped".to_owned(),
        })?;
    Ok(SpawnedChild {
        child,
        cgroup,
        stdin,
        stdout,
        stderr,
    })
}

/// Register the client-side ACP handlers and drive the connection.
#[allow(clippy::too_many_arguments)]
fn spawn_connection_task(
    stdin: ChildStdin,
    stdout: ChildStdout,
    permissions: AcpPermissionPolicy,
    sink: Arc<dyn SessionEventSink>,
    notification_drain: Arc<NotificationDrain>,
    terminal_context: Arc<TerminalHandlerContext>,
    fs_context: Arc<AcpFsContext>,
    exit: ExitReporter,
    trace_labels: crate::runtime::agent::acp_trace::TraceLabels,
) -> ConnectionTask {
    let handler_labels = Arc::new(HandlerLabels {
        agent_id: trace_labels.agent_id.clone(),
        target_id: trace_labels.target_id.clone(),
    });
    let transport = crate::runtime::agent::acp_trace::traced_lines(stdin, stdout, trace_labels);
    let (init_tx, connection_rx) = oneshot::channel::<InitializeOutcome>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let notification_queue = spawn_session_notification_queue(sink.clone(), permissions.clone());
    let bridge_notification_queue = notification_queue.clone();
    let permission_sink = sink;
    let create_context = Arc::clone(&terminal_context);
    let output_context = Arc::clone(&terminal_context);
    let wait_context = Arc::clone(&terminal_context);
    let kill_context = Arc::clone(&terminal_context);
    let release_context = terminal_context;
    let fs_read_context = Arc::clone(&fs_context);
    let fs_write_context = fs_context;
    let create_labels = Arc::clone(&handler_labels);
    let output_labels = Arc::clone(&create_labels);
    let wait_labels = Arc::clone(&create_labels);
    let kill_labels = Arc::clone(&create_labels);
    let release_labels = Arc::clone(&create_labels);
    let fs_read_labels = Arc::clone(&create_labels);
    let fs_write_labels = Arc::clone(&create_labels);
    let connection_labels = handler_labels;

    let task: JoinHandle<()> = tokio::spawn(async move {
        let run = Client
            .v1()
            .on_receive_request(
                async move |request: RequestPermissionRequest, responder, cx| {
                    let permissions = permissions.clone();
                    let sink = permission_sink.clone();
                    let cancellation = responder.cancellation();
                    cx.spawn(async move {
                        let outcome = match &permissions {
                            AcpPermissionPolicy::Service(service) => {
                                resolve_acp_permission(service, &sink, request, Some(cancellation))
                                    .await
                            }
                            AcpPermissionPolicy::AutoApprove => {
                                Ok(auto_approve_acp_permission(&request))
                            }
                            AcpPermissionPolicy::Cancel => Ok(RequestPermissionOutcome::Cancelled),
                        };
                        match outcome {
                            Ok(outcome) => responder.respond(RequestPermissionResponse::new(outcome)),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            // Terminal handlers must offload to spawned tasks: they can park a
            // long time and handler callbacks run on the connection's single
            // event loop, which has to keep serving concurrent calls.
            .on_receive_request(
                async move |request: CreateTerminalRequest, responder, cx| {
                    let context = Arc::clone(&create_context);
                    let labels = Arc::clone(&create_labels);
                    cx.spawn(async move {
                        let session_id = request.session_id.0.to_string();
                        match handle_create_terminal(&context, request).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => {
                                labels.log_error_answer(CLIENT_METHOD_NAMES.terminal_create, &session_id, &error);
                                responder.respond_with_error(error)
                            }
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: TerminalOutputRequest, responder, cx| {
                    let context = Arc::clone(&output_context);
                    let labels = Arc::clone(&output_labels);
                    cx.spawn(async move {
                        let session_id = request.session_id.0.to_string();
                        match handle_terminal_output(&context.registry, request).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => {
                                labels.log_error_answer(CLIENT_METHOD_NAMES.terminal_output, &session_id, &error);
                                responder.respond_with_error(error)
                            }
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: WaitForTerminalExitRequest, responder, cx| {
                    let context = Arc::clone(&wait_context);
                    let labels = Arc::clone(&wait_labels);
                    let cancellation = responder.cancellation();
                    cx.spawn(async move {
                        let session_id = request.session_id.0.to_string();
                        tokio::select! {
                            result = handle_wait_for_terminal_exit(&context.registry, request) => {
                                match result {
                                    Ok(response) => responder.respond(response),
                                    Err(error) => {
                                        labels.log_error_answer(CLIENT_METHOD_NAMES.terminal_wait_for_exit, &session_id, &error);
                                        responder.respond_with_error(error)
                                    }
                                }
                            }
                            () = cancellation.cancelled() => {
                                responder.respond_with_error(agent_client_protocol::Error::request_cancelled())
                            }
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: KillTerminalRequest, responder, cx| {
                    let context = Arc::clone(&kill_context);
                    let labels = Arc::clone(&kill_labels);
                    cx.spawn(async move {
                        let session_id = request.session_id.0.to_string();
                        match handle_kill_terminal(&context.registry, request).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => {
                                labels.log_error_answer(CLIENT_METHOD_NAMES.terminal_kill, &session_id, &error);
                                responder.respond_with_error(error)
                            }
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: ReleaseTerminalRequest, responder, cx| {
                    let context = Arc::clone(&release_context);
                    let labels = Arc::clone(&release_labels);
                    cx.spawn(async move {
                        let session_id = request.session_id.0.to_string();
                        match handle_release_terminal(&context.registry, request).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => {
                                labels.log_error_answer(CLIENT_METHOD_NAMES.terminal_release, &session_id, &error);
                                responder.respond_with_error(error)
                            }
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: ReadTextFileRequest, responder, cx| {
                    let context = Arc::clone(&fs_read_context);
                    let labels = Arc::clone(&fs_read_labels);
                    cx.spawn(async move {
                        let session_id = request.session_id.0.to_string();
                        match handle_read_text_file(&context, request).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => {
                                labels.log_error_answer(CLIENT_METHOD_NAMES.fs_read_text_file, &session_id, &error);
                                responder.respond_with_error(error)
                            }
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: WriteTextFileRequest, responder, cx| {
                    let context = Arc::clone(&fs_write_context);
                    let labels = Arc::clone(&fs_write_labels);
                    cx.spawn(async move {
                        let session_id = request.session_id.0.to_string();
                        match handle_write_text_file(&context, request).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => {
                                labels.log_error_answer(CLIENT_METHOD_NAMES.fs_write_text_file, &session_id, &error);
                                responder.respond_with_error(error)
                            }
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notification: AgentNotification, _cx| {
                    match notification {
                        // Runs inline, unlike the request handlers above: the
                        // drain barrier needs an update entered before the next
                        // message, including a prompt response, is dispatched.
                        AgentNotification::SessionNotification(session_note) => {
                            enqueue_session_notification(
                                &notification_queue,
                                Arc::clone(&notification_drain),
                                session_note,
                            )
                            .await;
                        }
                        other => {
                            tracing::debug!(
                                method = %other.method(),
                                "acp bridge dropped non-session notification"
                            );
                        }
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                let response = cx
                    .send_request(
                        InitializeRequest::new(ProtocolVersion::V1)
                            .client_capabilities(client_capabilities())
                            .client_info(Implementation::new("acp-stack", env!("CARGO_PKG_VERSION"))),
                    )
                    .block_task()
                    .await
                    .map_err(|err| err.to_string());
                // A failed send means `complete_initialize` already gave up (timeout) and
                // reported the failure itself.
                match response {
                    Ok(response) => {
                        // Hand the connection out so the bridge can dispatch
                        // session methods after this closure parks.
                        let _ = init_tx.send(Ok((response, cx.clone())));
                    }
                    Err(reason) => {
                        let _ = init_tx.send(Err(reason));
                        // Returning an error tears the connection down; the
                        // caller already saw the failure via the oneshot.
                        return Err(agent_client_protocol::Error::internal_error());
                    }
                }
                // A dropped shutdown sender also means "tear down now".
                let _ = shutdown_rx.await;
                Ok(())
            })
            .await;
        let planned = exit.planned_shutdown.load(Ordering::SeqCst);
        let bridge_exit = match run {
            Ok(()) if planned => AcpBridgeExit {
                pid: exit.pid,
                planned,
                reason: AcpBridgeExitReason::Shutdown,
                message: None,
                exit_status: None,
                signal: None,
            },
            Ok(()) => AcpBridgeExit {
                pid: exit.pid,
                planned,
                reason: AcpBridgeExitReason::ConnectionEnded,
                message: None,
                exit_status: None,
                signal: None,
            },
            Err(err) => {
                tracing::warn!(
                    error = %crate::error::report(&err),
                    agent_id = %connection_labels.agent_id,
                    target_id = connection_labels.target_id.as_deref(),
                    "acp bridge connection task exited with error",
                );
                AcpBridgeExit {
                    pid: exit.pid,
                    planned,
                    reason: AcpBridgeExitReason::ConnectionError,
                    message: Some(crate::error::persisted_report(&err)),
                    exit_status: None,
                    signal: None,
                }
            }
        };
        // Fails only once the bridge and every exit subscriber are gone.
        let _ = exit.tx.send(Some(bridge_exit));
    });

    ConnectionTask {
        task,
        connection_rx,
        shutdown_tx,
        notification_queue: bridge_notification_queue,
    }
}

/// Await the handshake result and snapshot the agent's capabilities; the SDK's
/// v1 client rejects any other protocol version before the response arrives. Every failure path MUST tear the spawned child down
/// and consume `connection_task`; only the success path hands it back.
async fn complete_initialize(
    child: &mut Child,
    cgroup: Option<&crate::runtime::sandbox::WorkloadCgroup>,
    connection_task: JoinHandle<()>,
    connection_rx: oneshot::Receiver<InitializeOutcome>,
    stderr: &agent_stderr::StderrCapture,
) -> Result<(AgentCapabilitiesDto, ConnectionTo<Agent>, JoinHandle<()>)> {
    let (init_response, connection) = match timeout(INITIALIZE_TIMEOUT, connection_rx).await {
        Ok(Ok(Ok((response, connection)))) => (response, connection),
        Ok(Ok(Err(reason))) => {
            fail_spawn(child, cgroup, connection_task, stderr).await;
            return Err(initialize_failed(reason, stderr));
        }
        Ok(Err(_)) => {
            fail_spawn(child, cgroup, connection_task, stderr).await;
            return Err(initialize_failed(
                "connection ended before initialize completed".to_owned(),
                stderr,
            ));
        }
        Err(_) => {
            fail_spawn(child, cgroup, connection_task, stderr).await;
            return Err(initialize_failed(
                format!(
                    "initialize did not return within {}s",
                    INITIALIZE_TIMEOUT.as_secs()
                ),
                stderr,
            ));
        }
    };

    let capabilities = match AgentCapabilitiesDto::from_initialize_response(&init_response) {
        Ok(capabilities) => capabilities,
        Err(error) => {
            fail_spawn(child, cgroup, connection_task, stderr).await;
            return Err(match error {
                StackError::AgentInitializeFailed { reason } => initialize_failed(reason, stderr),
                other => other,
            });
        }
    };
    Ok((capabilities, connection, connection_task))
}

/// `AgentInitializeFailed` with the adapter's last stderr lines appended, since an adapter that
/// dies while starting usually says why only there.
fn initialize_failed(reason: String, stderr: &agent_stderr::StderrCapture) -> StackError {
    StackError::AgentInitializeFailed {
        reason: format!("{reason}{}", stderr.reason_suffix()),
    }
}

/// Capabilities advertised to every agent at initialize. A flag flips only
/// once its agent->client handlers exist, since advertising ahead of them
/// invites calls we cannot serve.
fn client_capabilities() -> ClientCapabilities {
    ClientCapabilities::new()
        .fs(FileSystemCapabilities::new()
            .read_text_file(true)
            .write_text_file(true))
        .terminal(true)
        .session(
            ClientSessionCapabilities::new()
                .config_options(
                    SessionConfigOptionsCapabilities::new()
                        .boolean(BooleanConfigOptionCapabilities::new()),
                )
                .cursors(SessionCursorsCapabilities::new()),
        )
        .subagents(agent_client_protocol::v1::schema::SubagentCapabilities::new())
}

fn spawn_child_exit_watcher(child: Arc<TokioMutex<Option<Child>>>, exit: ExitReporter) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(CHILD_EXIT_POLL_INTERVAL).await;
            let status = {
                let mut guard = child.lock().await;
                let Some(child) = guard.as_mut() else {
                    return;
                };
                match child.try_wait() {
                    Ok(Some(status)) => {
                        *guard = None;
                        Some(status)
                    }
                    Ok(None) => None,
                    Err(err) => {
                        tracing::warn!(
                            error = %crate::error::report(&err),
                            pid = exit.pid,
                            "acp bridge child exit poll failed; polling again",
                        );
                        None
                    }
                }
            };
            let Some(status) = status else {
                continue;
            };
            let planned = exit.planned_shutdown.load(Ordering::SeqCst);
            // Fails only once the bridge and every exit subscriber are gone.
            let _ = exit.tx.send(Some(AcpBridgeExit {
                pid: exit.pid,
                planned,
                reason: AcpBridgeExitReason::ProcessExited,
                message: None,
                exit_status: status.code(),
                signal: exit_signal(&status),
            }));
            return;
        }
    });
}

/// Spawn-error cleanup: abort the SDK task, kill the whole process group, then
/// reap. The pgroup kill is required, because without it grandchildren forked
/// between spawn and initialize-failure survive.
async fn fail_spawn(
    child: &mut Child,
    cgroup: Option<&crate::runtime::sandbox::WorkloadCgroup>,
    connection_task: JoinHandle<()>,
    stderr: &agent_stderr::StderrCapture,
) {
    connection_task.abort();
    if let Err(error) = connection_task.await
        && !error.is_cancelled()
    {
        tracing::warn!(
            error = %crate::error::report(&error),
            pid = child.id(),
            "acp bridge connection task panicked before initialize completed",
        );
    }
    kill_tokio_process_group(child);
    if let Some(cgroup) = cgroup {
        cgroup.kill();
    }
    if let Err(error) = child.wait().await {
        tracing::warn!(
            error = %crate::error::report(&error),
            pid = child.id(),
            "failed to reap an agent that did not initialize",
        );
    }
    stderr.finish().await;
}

/// Resolve a configured command path the same way process spawning will: an absolute
/// path as is, a bare name on the managed search path. Config validation refuses a
/// relative path with a separator, which would resolve against the workload-writable cwd.
pub(crate) fn resolve_command_path(command: &str, home: &Path) -> Option<PathBuf> {
    if command.is_empty() {
        return None;
    }
    let as_path = Path::new(command);
    if as_path.is_absolute() {
        return if as_path.is_file() {
            Some(as_path.to_path_buf())
        } else {
            None
        };
    }
    if command.contains('/') {
        return None;
    }
    for dir in command_search_paths(home) {
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// PATH for a workload process: the managed search dirs under the runtime `home`, minus any the
/// workload identity can write.
pub(crate) fn workload_process_path(
    home: &Path,
    sandbox: &crate::runtime::sandbox::SandboxProfile,
) -> Option<std::ffi::OsString> {
    let paths = sandbox.without_workload_writable(command_search_paths(home));
    if paths.is_empty() {
        None
    } else {
        std::env::join_paths(paths).ok()
    }
}

fn command_search_paths(home: &Path) -> Vec<PathBuf> {
    crate::runtime::process_runner::managed_search_dirs(home, &[])
}
