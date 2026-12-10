// Persistent multiplexed RPC session over a single SSH relay connection.
//
// When both `mm` and `mmd` advertise the `multiplex` session capability in
// `ClientHello`/`ServerHello`, one open `ssh` + `mm-relay` + `mmd` session
// serves all unary requests concurrently, keyed by `request_id`. Older daemons
// that do not advertise `multiplex` fall back seamlessly to one-request
// channels over the shared OpenSSH `ControlMaster`.

/// What multiplexed session state an endpoint currently holds.
#[derive(Default)]
enum MultiplexSlot {
    /// No multiplexed session has been opened yet.
    #[default]
    Empty,
    /// The remote daemon did not advertise `multiplex`; use per-RPC channels.
    Unsupported,
    /// An active persistent multiplexed session.
    Connected(std::sync::Arc<MultiplexSession>),
}

type PendingFrameMap = std::collections::HashMap<
    uuid::Uuid,
    tokio::sync::oneshot::Sender<Result<ServerFrame, MmError>>,
>;
type SharedPendingFrames = std::sync::Arc<std::sync::Mutex<PendingFrameMap>>;

/// One live SSH relay session carrying multiple concurrent unary RPCs.
struct MultiplexSession {
    subject: String,
    protocol: u16,
    daemon_version: String,
    writer: std::sync::Arc<tokio::sync::Mutex<ChildStdin>>,
    pending: SharedPendingFrames,
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    child: std::sync::Mutex<Option<ManagedChild>>,
    reader_task: tokio::task::JoinHandle<()>,
    _known_hosts: tempfile::NamedTempFile,
    _inline_key: Option<tempfile::NamedTempFile>,
}

impl std::fmt::Debug for MultiplexSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MultiplexSession")
            .field("subject", &self.subject)
            .field("protocol", &self.protocol)
            .field("closed", &self.closed.load(std::sync::atomic::Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl MultiplexSession {
    fn from_connection(connection: Connection) -> std::sync::Arc<Self> {
        let Connection {
            subject,
            protocol,
            daemon_version,
            child,
            stdin,
            mut stdout,
            sent: _,
            _known_hosts,
            _inline_key,
            askpass: _,
            multiplex: _,
        } = connection;
        let writer = std::sync::Arc::new(tokio::sync::Mutex::new(stdin));
        let pending: SharedPendingFrames =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let reader_pending = std::sync::Arc::clone(&pending);
        let reader_closed = std::sync::Arc::clone(&closed);
        let reader_subject = subject.clone();
        let reader_task = tokio::spawn(async move {
            loop {
                match stdout.next::<ServerFrame>().await {
                    Ok(Some(frame)) => {
                        let request_id = match &frame {
                            ServerFrame::Result { request_id, .. } => Some(*request_id),
                            ServerFrame::Error { request_id, .. } => *request_id,
                            _ => None,
                        };
                        if let Some(request_id) = request_id {
                            let sender = reader_pending
                                .lock()
                                .ok()
                                .and_then(|mut map| map.remove(&request_id));
                            if let Some(sender) = sender {
                                let _delivered = sender.send(Ok(frame));
                            }
                        } else if let ServerFrame::Error { error, .. } = frame {
                            // Session-level error with no request id fails every pending waiter.
                            reader_closed.store(true, std::sync::atomic::Ordering::SeqCst);
                            let waiters = reader_pending
                                .lock()
                                .map(|mut map| std::mem::take(&mut *map))
                                .unwrap_or_default();
                            for (_, sender) in waiters {
                                let _notified = sender.send(Err(server_error(error.clone())));
                            }
                            return;
                        }
                    }
                    Ok(None) | Err(_) => {
                        reader_closed.store(true, std::sync::atomic::Ordering::SeqCst);
                        let waiters = reader_pending
                            .lock()
                            .map(|mut map| std::mem::take(&mut *map))
                            .unwrap_or_default();
                        for (_, sender) in waiters {
                            let _notified = sender
                                .send(Err(disconnect(&reader_subject, MutationState::Unknown)));
                        }
                        return;
                    }
                }
            }
        });

        std::sync::Arc::new(Self {
            subject,
            protocol,
            daemon_version,
            writer,
            pending,
            closed,
            child: std::sync::Mutex::new(Some(child)),
            reader_task,
            _known_hosts,
            _inline_key,
        })
    }

    fn is_open(&self) -> bool {
        !self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.reader_task.abort();
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.take()
        {
            drop(child);
        }
        if let Ok(mut map) = self.pending.lock() {
            for (_, sender) in map.drain() {
                let _notified = sender.send(Err(disconnect(&self.subject, MutationState::Unknown)));
            }
        }
    }

    async fn call(
        &self,
        scope: RemoteScope,
        method: RemoteMethod,
        timeout: Duration,
        disconnect_state: MutationState,
    ) -> Result<RemoteResult, (MmError, bool)> {
        if let Err(error) = crate::domain::remote::require_protocol(
            self.protocol,
            method.protocol(),
            (&self.subject, &self.daemon_version),
            &format!("`{}`", method.name()),
        ) {
            return Err((error, false));
        }
        if !self.is_open() {
            return Err((disconnect(&self.subject, MutationState::NotStarted), true));
        }
        let asked = method.name();
        let request_id = uuid::Uuid::new_v4();
        let frame = request_frame(self.protocol, request_id, scope, method, timeout)
            .map_err(|error| (error, false))?;

        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut map = self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(request_id, tx);
        }

        // Write the request frame; if writing fails before anything reached
        // the daemon, callers may reconnect for read-only methods.
        {
            let mut writer = self.writer.lock().await;
            if write_frame(&mut *writer, &frame).await.is_err() {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&request_id);
                }
                self.close();
                return Err((disconnect(&self.subject, MutationState::NotStarted), true));
            }
        }

        // Ensure cancellation/drop cleans up `pending` and notifies `mmd`.
        let mut cancel_guard = PendingCancelGuard {
            pending: std::sync::Arc::clone(&self.pending),
            writer: std::sync::Arc::clone(&self.writer),
            closed: std::sync::Arc::clone(&self.closed),
            protocol: self.protocol,
            request_id,
            completed: false,
        };

        let received = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(frame))) => {
                cancel_guard.completed = true;
                frame
            }
            Ok(Ok(Err(error))) => {
                cancel_guard.completed = true;
                let retryable = !self.is_open() && disconnect_state == MutationState::NotStarted;
                let error = if disconnect_state == MutationState::NotStarted
                    && matches!(error, MmError::Unreachable { .. })
                {
                    disconnect(&self.subject, MutationState::NotStarted)
                } else {
                    error
                };
                return Err((error, retryable));
            }
            Ok(Err(_)) => {
                cancel_guard.completed = true;
                let retryable = disconnect_state == MutationState::NotStarted;
                return Err((disconnect(&self.subject, disconnect_state), retryable));
            }
            Err(_) => {
                return Err((
                    late(&self.subject, asked, timeout, disconnect_state),
                    false,
                ));
            }
        };

        let agreed = self.protocol;
        match received {
            ServerFrame::Result {
                version,
                request_id: got,
                result,
            } if version == agreed && got == request_id => Ok(*result),
            ServerFrame::Error {
                version,
                request_id: got,
                error,
            } if version == agreed && (got.is_none() || got == Some(request_id)) => {
                Err((server_error(error), false))
            }
            _ => Err((protocol("remote response did not match the request"), false)),
        }
    }
}

impl Drop for MultiplexSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Removes a pending request entry on drop and sends `ClientFrame::Cancel`
/// asynchronously when a multiplexed request is timed out or cancelled.
struct PendingCancelGuard {
    pending: SharedPendingFrames,
    writer: std::sync::Arc<tokio::sync::Mutex<ChildStdin>>,
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    protocol: u16,
    request_id: uuid::Uuid,
    completed: bool,
}

impl Drop for PendingCancelGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if let Ok(mut map) = self.pending.lock() {
            map.remove(&self.request_id);
        }
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let writer = std::sync::Arc::clone(&self.writer);
        let frame = ClientFrame::Cancel {
            version: self.protocol,
            request_id: self.request_id,
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut guard = writer.lock().await;
                let _sent_cancel = write_frame(&mut *guard, &frame).await;
            });
        }
    }
}

impl SshRemoteTransport {
    /// Sends one unary request over the endpoint's persistent multiplexed
    /// session when supported by `mmd`, falling back seamlessly to a
    /// single-request channel over the shared `ControlMaster` for older hosts.
    async fn unary_multiplexed(
        &self,
        scope: RemoteScope,
        method: RemoteMethod,
        timeout: Duration,
        disconnect_state: MutationState,
    ) -> Result<RemoteResult, MmError> {
        let mut retried = false;
        loop {
            enum Choice {
                Session(std::sync::Arc<MultiplexSession>),
                Single(Box<Connection>),
                Unsupported,
            }

            let choice = {
                let mut slot = self.endpoint.multiplex.lock().await;
                match &*slot {
                    MultiplexSlot::Unsupported => Choice::Unsupported,
                    MultiplexSlot::Connected(session) if session.is_open() => {
                        Choice::Session(std::sync::Arc::clone(session))
                    }
                    _ => {
                        let connection = self.endpoint.connect_multiplex().await?;
                        if connection.multiplex {
                            let session = MultiplexSession::from_connection(connection);
                            *slot = MultiplexSlot::Connected(std::sync::Arc::clone(&session));
                            Choice::Session(session)
                        } else {
                            *slot = MultiplexSlot::Unsupported;
                            Choice::Single(Box::new(connection))
                        }
                    }
                }
            };

            match choice {
                Choice::Unsupported => {
                    return self
                        .unary_single(scope, method, timeout, disconnect_state)
                        .await;
                }
                Choice::Single(connection) => {
                    return self
                        .unary_on_connection(*connection, scope, method, timeout, disconnect_state)
                        .await;
                }
                Choice::Session(session) => {
                    let can_retry = !retried && !method.is_mutation();
                    match session
                        .call(scope.clone(), method.clone(), timeout, disconnect_state)
                        .await
                    {
                        Ok(result) => return Ok(result),
                        Err((_error, true)) if can_retry => {
                            let mut slot = self.endpoint.multiplex.lock().await;
                            if matches!(&*slot, MultiplexSlot::Connected(current) if std::sync::Arc::ptr_eq(current, &session)) {
                                *slot = MultiplexSlot::Empty;
                            }
                            session.close();
                            retried = true;
                            continue;
                        }
                        Err((error, _)) => return Err(error),
                    }
                }
            }
        }
    }
}
