// Persistent multiplexed daemon sessions: one SSH/relay connection serves
// many concurrent unary requests keyed by `request_id`.
//
// Each request still runs full authorization, audit logging, turn gating,
// access rechecks, and cancellation independently. Response frames are
// buffered per request and flushed atomically under a shared writer lock so
// concurrent answers never interleave on the wire.

/// Maximum unary requests served concurrently on one multiplexed session.
const MAX_MULTIPLEX_IN_FLIGHT: usize = 32;
/// How long an idle multiplexed session stays open with no request running.
const MULTIPLEX_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

type CancelMap = std::sync::Mutex<std::collections::HashMap<uuid::Uuid, tokio::sync::watch::Sender<bool>>>;

/// Waits until a multiplexed request is cancelled or its session ends.
async fn wait_cancelled(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    let _waited = cancel.wait_for(|cancelled| *cancelled).await;
}

fn cancel_all(cancels: &CancelMap) {
    if let Ok(map) = cancels.lock() {
        for sender in map.values() {
            let _signaled = sender.send(true);
        }
    }
}

fn remove_cancel(cancels: &CancelMap, id: uuid::Uuid) {
    if let Ok(mut map) = cancels.lock() {
        map.remove(&id);
    }
}

impl RemoteDaemon {
    /// Serves unary requests concurrently on one authenticated session until
    /// the client closes it or it sits idle with no request in flight.
    async fn serve_multiplexed<R, W>(
        &self,
        reader: &mut FrameReader<&mut R>,
        writer: &mut W,
        session: AuthenticatedSession,
        agreed: Agreed,
    ) -> Result<(), MmError>
    where
        R: AsyncRead + Unpin + Send + ?Sized,
        W: AsyncWrite + Unpin + Send + ?Sized,
    {
        use futures_util::stream::{FuturesUnordered, StreamExt as _};
        use std::future::Future;
        use std::pin::Pin;

        let shared_writer = tokio::sync::Mutex::new(writer);
        let cancels = CancelMap::default();
        let mut in_flight: FuturesUnordered<Pin<Box<dyn Future<Output = uuid::Uuid> + Send + '_>>> =
            FuturesUnordered::new();
        let mut eof = false;

        loop {
            if eof {
                match in_flight.next().await {
                    Some(finished) => remove_cancel(&cancels, finished),
                    None => return Ok(()),
                }
                continue;
            }
            if in_flight.len() >= MAX_MULTIPLEX_IN_FLIGHT {
                if let Some(finished) = in_flight.next().await {
                    remove_cancel(&cancels, finished);
                }
                continue;
            }
            let idle = in_flight.is_empty();
            let next_raw = next_multiplex_frame(reader, idle);
            let frame_bytes = tokio::select! {
                completed = in_flight.next(), if !idle => {
                    if let Some(finished) = completed {
                        remove_cancel(&cancels, finished);
                    }
                    continue;
                }
                raw = next_raw => match raw {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) | Err(_) => {
                        eof = true;
                        cancel_all(&cancels);
                        continue;
                    }
                }
            };
            match self
                .admit_multiplex_frame(&shared_writer, &cancels, &session, &agreed, &frame_bytes)
                .await
            {
                AdmitOutcome::Launch(prepared, cancel_rx) => {
                    let prepared = *prepared;
                    let request_id = prepared.context.request_id;
                    let shared_writer_ref = &shared_writer;
                    in_flight.push(Box::pin(async move {
                        self.run_multiplexed_request(shared_writer_ref, prepared, cancel_rx)
                            .await;
                        request_id
                    }));
                }
                AdmitOutcome::Handled => {}
                AdmitOutcome::WriteFailed => {
                    eof = true;
                    cancel_all(&cancels);
                }
            }
        }
    }

    /// Decodes, validates, and authorizes one incoming multiplexed frame.
    async fn admit_multiplex_frame<W>(
        &self,
        shared_writer: &tokio::sync::Mutex<&mut W>,
        cancels: &CancelMap,
        session: &AuthenticatedSession,
        agreed: &Agreed,
        frame_bytes: &[u8],
    ) -> AdmitOutcome
    where
        W: AsyncWrite + Unpin + Send + ?Sized,
    {
        let frame = match decode_frame::<ClientFrame>(frame_bytes) {
            Ok(frame) => frame,
            Err(error) => {
                let mut reply = Vec::new();
                let _refused = refuse_unread(&mut reply, agreed, frame_bytes, error).await;
                return flush_or_eof(shared_writer, &reply).await;
            }
        };
        match frame {
            ClientFrame::Cancel { request_id, .. } => {
                if let Ok(map) = cancels.lock()
                    && let Some(sender) = map.get(&request_id)
                {
                    let _signaled = sender.send(true);
                }
                AdmitOutcome::Handled
            }
            ClientFrame::Request {
                version,
                request_id,
                operation_nonce,
                deadline_unix_ms,
                scope,
                method,
            } => {
                let mut reply = Vec::new();
                let Some(received) = validate_multiplex_request(
                    &mut reply,
                    agreed,
                    (version, request_id, operation_nonce, deadline_unix_ms),
                    scope,
                    method,
                )
                .await
                else {
                    return flush_or_eof(shared_writer, &reply).await;
                };
                match self.authorize_request(&mut reply, session, received).await {
                    Ok(Some(prepared)) => {
                        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                        if let Ok(mut map) = cancels.lock() {
                            map.insert(request_id, cancel_tx);
                        }
                        AdmitOutcome::Launch(Box::new(prepared), cancel_rx)
                    }
                    Ok(None) => flush_or_eof(shared_writer, &reply).await,
                    Err(error) => {
                        let _sent = send_operation_error(
                            &mut reply,
                            (agreed.protocol, request_id),
                            &error,
                            MutationState::NotStarted,
                        )
                        .await;
                        flush_or_eof(shared_writer, &reply).await
                    }
                }
            }
            _ => AdmitOutcome::Handled,
        }
    }

    /// Executes one authorized unary request inside a multiplexed session,
    /// watching `cancel` for per-request cancellation or session EOF and
    /// writing its response frame atomically under `shared_writer`.
    async fn run_multiplexed_request<W>(
        &self,
        shared_writer: &tokio::sync::Mutex<&mut W>,
        prepared: PreparedRequest,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) where
        W: AsyncWrite + Unpin + Send + ?Sized,
    {
        let method_name = prepared.method.name();
        let mutation = prepared.method.is_mutation();
        let _phase = crate::app::timing::phase_of("request", &method_name);
        let context = prepared.context;
        if let Err(error) =
            unwritten_for_read(mutation, self.audit(&context, method_name, "authorized", None))
        {
            let mut buffer = Vec::new();
            let _concluded = self
                .conclude(
                    &mut buffer,
                    &context,
                    (method_name, mutation),
                    RequestOutcome::Failed(error, false),
                )
                .await;
            let _flushed = flush_shared(shared_writer, &buffer).await;
            return;
        }
        let (abort, registration) = futures_util::future::AbortHandle::new_pair();
        let entered = self
            .enter_in_turn_multiplexed(&mut cancel, &context, &prepared.method, (prepared.timeout, abort))
            .await;
        let mut buffer = Vec::new();
        let outcome = match entered {
            Ok(entered) => {
                self.run_unary_multiplexed(
                    &mut cancel,
                    &mut buffer,
                    &context,
                    prepared.method,
                    (prepared.timeout, entered),
                    registration,
                )
                .await
            }
            Err(error) => RequestOutcome::Failed(error, false),
        };
        let outcome = match outcome {
            RequestOutcome::Done => match flush_shared(shared_writer, &buffer).await {
                Ok(()) => {
                    buffer.clear();
                    RequestOutcome::Done
                }
                Err(error) => {
                    buffer.clear();
                    RequestOutcome::Undelivered(error)
                }
            },
            other => {
                buffer.clear();
                other
            }
        };
        if let Err(error) = self
            .conclude(&mut buffer, &context, (method_name, mutation), outcome)
            .await
        {
            tracing::debug!(request_id = %context.request_id, %error, "multiplexed request conclusion failed");
        }
        if !buffer.is_empty() {
            let _flushed = flush_shared(shared_writer, &buffer).await;
        }
    }

    async fn enter_in_turn_multiplexed(
        &self,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
        context: &RemoteRequestContext,
        method: &RemoteMethod,
        (timeout, abort): (Duration, futures_util::future::AbortHandle),
    ) -> Result<Option<(MutationPass, Option<Authorization>)>, MmError> {
        if matches!(method, RemoteMethod::ApplyDeployment { .. }) {
            self.refuse_while_rolling(&context.scope)?;
        }
        let entering = self.enter_mutation(context, method, (timeout, abort));
        if !method.takes_turn() {
            return entering.await;
        }
        tokio::select! {
            entered = entering => entered,
            () = wait_cancelled(cancel) => Err(MmError::Cancelled {
                message: "the client went away before this request had its turn, so nothing was changed".to_owned(),
            }),
        }
    }

    async fn run_unary_multiplexed(
        &self,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
        buffer: &mut Vec<u8>,
        context: &RemoteRequestContext,
        method: RemoteMethod,
        (timeout, entered): (Duration, Option<(MutationPass, Option<Authorization>)>),
        registration: futures_util::future::AbortRegistration,
    ) -> RequestOutcome {
        let mutation = method.is_mutation();
        let running = entered.as_ref().and_then(|(pass, _)| pass.running());
        if *cancel.borrow() {
            return RequestOutcome::Failed(
                MmError::Cancelled {
                    message: "the client went away before this request ran, so it was not run"
                        .to_owned(),
                },
                false,
            );
        }
        let abandoned = running.as_ref().map(|_| method.clone());
        let begun = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut delivery = Answering {
            inner: buffer,
            begun: Arc::clone(&begun),
        };
        let work = futures_util::future::Abortable::new(
            self.dispatch_unary(&mut delivery, context, method, (timeout, entered)),
            registration,
        );
        tokio::pin!(work);
        let ended = tokio::select! {
            ended = &mut work => ended,
            () = wait_cancelled(cancel) => {
                if let Some(running) = &running {
                    running.ask_to_stop(Stop::ClientGone);
                    (&mut work).await
                } else {
                    return RequestOutcome::Failed(
                        MmError::Cancelled {
                            message: "the request was cancelled by the client".to_owned(),
                        },
                        false,
                    );
                }
            }
        };
        self.finish_multiplexed_outcome(context, (timeout, mutation), running.as_ref(), abandoned.as_ref(), &begun, ended)
    }

    fn finish_multiplexed_outcome(
        &self,
        context: &RemoteRequestContext,
        (timeout, mutation): (Duration, bool),
        running: Option<&Arc<Running>>,
        abandoned: Option<&RemoteMethod>,
        begun: &std::sync::atomic::AtomicBool,
        ended: Result<Result<(), MmError>, futures_util::future::Aborted>,
    ) -> RequestOutcome {
        match ended {
            Ok(Ok(())) => RequestOutcome::Done,
            Ok(Err(error)) if begun.load(std::sync::atomic::Ordering::SeqCst) => {
                let cancelled = running
                    .and_then(|running| running.stopping())
                    .is_some_and(|stop| stop.is_cancellation());
                if let Some(method) = abandoned.filter(|_| !cancelled)
                    && let Err(record) = self.free_after_undelivered(context, method)
                {
                    tracing::warn!(%record, "could not free the environment of a client that is gone");
                }
                RequestOutcome::Undelivered(error)
            }
            Ok(Err(error)) => RequestOutcome::Failed(error, mutation),
            Err(futures_util::future::Aborted) => {
                let stop = running
                    .and_then(|running| running.stopping())
                    .unwrap_or(Stop::Deadline);
                let error = running.map_or_else(
                    || deadline_passed(timeout),
                    |running| stop.error(&running.info()),
                );
                if let Some(method) = abandoned
                    && let Err(record) = self.note_abandoned(context, method, &stop)
                {
                    tracing::warn!(%record, "could not record an operation that was dropped");
                }
                RequestOutcome::Failed(error, true)
            }
        }
    }
}

enum AdmitOutcome {
    Launch(Box<PreparedRequest>, tokio::sync::watch::Receiver<bool>),
    Handled,
    WriteFailed,
}

async fn next_multiplex_frame<R: AsyncRead + Unpin + Send + ?Sized>(
    reader: &mut FrameReader<&mut R>,
    idle: bool,
) -> Result<Option<Vec<u8>>, MmError> {
    if idle {
        match tokio::time::timeout(MULTIPLEX_IDLE_TIMEOUT, reader.next_raw()).await {
            Ok(result) => result,
            Err(_) => Ok(None),
        }
    } else {
        reader.next_raw().await
    }
}

async fn validate_multiplex_request(
    reply: &mut Vec<u8>,
    agreed: &Agreed,
    (version, request_id, operation_nonce, deadline_unix_ms): (u16, uuid::Uuid, uuid::Uuid, i64),
    scope: RemoteScope,
    method: Box<RemoteMethod>,
) -> Option<ReceivedRequest> {
    if version != agreed.protocol && version != agreed.offered {
        let _sent = send_operation_error(
            reply,
            (agreed.protocol, request_id),
            &protocol(&format!(
                "the request has protocol {version}, and the session agreed on {}",
                agreed.protocol
            )),
            MutationState::NotStarted,
        )
        .await;
        return None;
    }
    if streams(&method) {
        let _sent = send_operation_error(
            reply,
            (agreed.protocol, request_id),
            &protocol("streaming requests require their own session"),
            MutationState::NotStarted,
        )
        .await;
        return None;
    }
    let now = match now_unix_ms() {
        Ok(now) => now,
        Err(error) => {
            let _sent = send_operation_error(
                reply,
                (agreed.protocol, request_id),
                &error,
                MutationState::NotStarted,
            )
            .await;
            return None;
        }
    };
    if deadline_unix_ms <= now
        || deadline_unix_ms.saturating_sub(now)
            > i64::try_from(MAX_REQUEST_TIMEOUT_MS).unwrap_or(i64::MAX)
    {
        let _sent = send_error(
            reply,
            (agreed.protocol, Some(request_id)),
            remote_error(
                "MM_REMOTE_DEADLINE",
                "request deadline is expired or outside the supported bound",
                true,
                MutationState::NotStarted,
            ),
        )
        .await;
        return None;
    }
    if let Err(message) = scope.validate() {
        let _sent = send_operation_error(
            reply,
            (agreed.protocol, request_id),
            &MmError::Security { message },
            MutationState::NotStarted,
        )
        .await;
        return None;
    }
    Some(ReceivedRequest {
        request_id,
        operation_nonce,
        deadline_unix_ms,
        scope,
        method,
        now_unix_ms: now,
        protocol: agreed.protocol,
    })
}

async fn flush_or_eof<W: AsyncWrite + Unpin + ?Sized>(
    shared_writer: &tokio::sync::Mutex<&mut W>,
    bytes: &[u8],
) -> AdmitOutcome {
    if flush_shared(shared_writer, bytes).await.is_err() {
        AdmitOutcome::WriteFailed
    } else {
        AdmitOutcome::Handled
    }
}

async fn flush_shared<W: AsyncWrite + Unpin + ?Sized>(
    shared_writer: &tokio::sync::Mutex<&mut W>,
    bytes: &[u8],
) -> Result<(), MmError> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut guard = shared_writer.lock().await;
    use tokio::io::AsyncWriteExt as _;
    guard.write_all(bytes).await.map_err(|source| MmError::Io {
        context: "writing multiplexed remote frame".to_owned(),
        source,
    })?;
    guard.flush().await.map_err(|source| MmError::Io {
        context: "flushing multiplexed remote frame".to_owned(),
        source,
    })
}
