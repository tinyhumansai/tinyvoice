//! Portable live-session regression fixtures.

use super::*;

fn read_request(handle: &LiveHandle, ack: Option<u64>) -> LiveReadRequest {
    LiveReadRequest {
        handle: handle.clone(),
        acknowledged_batch: ack,
    }
}

#[tokio::test(start_paused = true)]
async fn abandoned_reservations_expire_without_evicting_running_sessions() -> tinybus::Result<()> {
    let sessions = Sessions::default();
    let active = sessions.reserve()?.handle;
    sessions
        .lease(&active)?
        .phase
        .lock()
        .map_err(|_| unavailable())?
        .state = LiveState::Running;
    for _ in 1..MAX_LEASES {
        sessions.reserve()?;
    }
    assert!(sessions.reserve().is_err());
    tokio::time::advance(RESERVATION_TTL).await;
    sessions.reserve()?;
    assert_eq!(
        sessions.lease(&active)?.status(active)?.state,
        LiveState::Running
    );
    assert_eq!(sessions.leases.lock().map_err(|_| unavailable())?.len(), 2);
    sessions.shutdown().await
}

#[tokio::test]
async fn unacknowledged_batches_replay_without_repeating_committed_persistence()
-> tinybus::Result<()> {
    let sessions = Sessions::default();
    let handle = sessions.reserve()?.handle;
    let lease = sessions.lease(&handle)?;
    let group = vec![LiveOutput::Persist {
        role: tinyvoice_bus::live::TranscriptRole::User,
        text: "first".into(),
    }];
    lease
        .outputs
        .send(group.clone())
        .await
        .map_err(|_| unavailable())?;
    let first = sessions.read(read_request(&handle, None)).await?;
    lease
        .outputs
        .send(vec![LiveOutput::Persist {
            role: tinyvoice_bus::live::TranscriptRole::Agent,
            text: "second".into(),
        }])
        .await
        .map_err(|_| unavailable())?;
    assert_eq!(first.outputs, group);
    assert_eq!(sessions.read(read_request(&handle, None)).await?, first);
    assert!(
        sessions
            .read(read_request(&handle, Some(first.batch + 1)))
            .await
            .is_err()
    );
    let second = sessions
        .read(read_request(&handle, Some(first.batch)))
        .await?;
    assert_eq!(second.batch, first.batch + 1);
    assert_eq!(
        sessions
            .read(read_request(&handle, Some(first.batch)))
            .await?,
        second
    );
    let empty = sessions
        .read(read_request(&handle, Some(second.batch)))
        .await?;
    assert_eq!(empty.outputs, vec![]);
    assert_eq!(empty.batch, second.batch);
    sessions.shutdown().await
}

struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn blocked_task(lease: &Lease, dropped: Arc<AtomicBool>) -> tinybus::Result<()> {
    lease.phase.lock().map_err(|_| unavailable())?.task = Some(tokio::spawn(async move {
        let _guard = Dropped(dropped);
        std::future::pending::<()>().await;
    }));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn unresponsive_cleanup_is_aborted_and_release_retries_do_not_restart_it()
-> tinybus::Result<()> {
    let sessions = Sessions::default();
    let handle = sessions.reserve()?.handle;
    let lease = sessions.lease(&handle)?;
    let dropped = Arc::new(AtomicBool::new(false));
    blocked_task(&lease, dropped.clone())?;
    tokio::task::yield_now().await;
    let before = tokio::time::Instant::now();
    assert!(sessions.release(handle.clone()).await.is_err());
    assert_eq!(before.elapsed(), std::time::Duration::from_secs(2));
    assert!(dropped.load(Ordering::SeqCst));
    assert!(lease.cancelled.load(Ordering::SeqCst));
    assert_eq!(
        sessions.release(handle.clone()).await?.state,
        LiveState::Closed
    );
    assert!(sessions.lease(&handle).is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_has_one_cleanup_deadline_for_all_unresponsive_sessions() -> tinybus::Result<()> {
    let sessions = Sessions::default();
    let mut guards = Vec::new();
    for _ in 0..3 {
        let handle = sessions.reserve()?.handle;
        let dropped = Arc::new(AtomicBool::new(false));
        let lease = sessions.lease(&handle)?;
        blocked_task(&lease, dropped.clone())?;
        guards.push(dropped);
    }
    tokio::task::yield_now().await;
    let before = tokio::time::Instant::now();
    assert!(sessions.shutdown().await.is_err());
    assert_eq!(before.elapsed(), std::time::Duration::from_secs(2));
    assert!(guards.iter().all(|guard| guard.load(Ordering::SeqCst)));
    assert!(sessions.reserve().is_err());
    sessions.shutdown().await
}

#[tokio::test]
async fn dropping_module_aborts_owned_workers_without_waiting_for_host_cleanup()
-> tinybus::Result<()> {
    let sessions = Sessions::default();
    let handle = sessions.reserve()?.handle;
    let dropped = Arc::new(AtomicBool::new(false));
    let lease = sessions.lease(&handle)?;
    blocked_task(&lease, dropped.clone())?;
    tokio::task::yield_now().await;
    drop(sessions);
    tokio::task::yield_now().await;
    assert!(dropped.load(Ordering::SeqCst));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancelling_release_does_not_detach_the_owned_provider_worker() -> tinybus::Result<()> {
    let sessions = Arc::new(Sessions::default());
    let handle = sessions.reserve()?.handle;
    let lease = sessions.lease(&handle)?;
    let dropped = Arc::new(AtomicBool::new(false));
    blocked_task(&lease, dropped.clone())?;
    tokio::task::yield_now().await;
    let releasing = tokio::spawn(async move { sessions.release(handle).await });
    tokio::task::yield_now().await;
    assert!(
        lease
            .phase
            .lock()
            .map_err(|_| unavailable())?
            .task
            .is_none()
    );
    releasing.abort();
    let _ = releasing.await;
    tokio::task::yield_now().await;
    assert!(dropped.load(Ordering::SeqCst));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancelling_session_wakes_provider_and_transport_coordinators() -> tinybus::Result<()> {
    let lease = Arc::new(Lease::new());
    let mut waiters = tokio::task::JoinSet::new();
    for _ in 0..2 {
        let lease = lease.clone();
        waiters.spawn(async move {
            lease.wait_cancelled().await;
        });
    }
    tokio::task::yield_now().await;
    lease.cancel();
    tokio::time::timeout(std::time::Duration::from_millis(10), async {
        while waiters.join_next().await.is_some() {}
    })
    .await
    .map_err(|_| unavailable())?;
    Ok(())
}

#[tokio::test]
async fn native_input_preserves_audio_interrupt_and_close_and_rejects_malformed_bounds()
-> tinybus::Result<()> {
    use base64::Engine as _;
    use tinyagents_live::tinyliveagents::{ClientCommand, LiveSession};
    let sessions = Sessions::default();
    assert!(format!("{sessions:?}").contains("closed"));
    let handle = sessions.reserve()?.handle;
    let lease = sessions.lease(&handle)?;
    let (commands, mut rx) = mpsc::channel(8);
    let (_events, events) = mpsc::channel(8);
    let native = LiveSession::from_channels(commands, events);
    {
        let mut phase = lease.phase.lock().map_err(|_| unavailable())?;
        phase.sender = Some(native.sender());
        phase.state = LiveState::Running;
    }
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    for command in [
        LiveCommand::Audio {
            pcm16_base64: "!!".into(),
        },
        LiveCommand::Audio {
            pcm16_base64: encode(&[1]),
        },
        LiveCommand::Audio {
            pcm16_base64: "x".repeat(MAX_AUDIO_BYTES * 2),
        },
        LiveCommand::Text {
            text: "x".repeat(MAX_TEXT_BYTES + 1),
        },
    ] {
        assert!(
            send_lease(
                &lease,
                LiveSendRequest {
                    handle: handle.clone(),
                    command
                }
            )
            .await
            .is_err()
        );
    }
    for command in [
        LiveCommand::Audio {
            pcm16_base64: encode(&[1, 2]),
        },
        LiveCommand::Interrupt,
        LiveCommand::Stop,
    ] {
        send_lease(
            &lease,
            LiveSendRequest {
                handle: handle.clone(),
                command,
            },
        )
        .await?;
    }
    assert!(
        matches!(rx.recv().await, Some(ClientCommand::Audio(bytes)) if bytes.as_ref() == [1,2])
    );
    assert!(matches!(rx.recv().await, Some(ClientCommand::Interrupt)));
    assert!(matches!(rx.recv().await, Some(ClientCommand::Close)));
    sessions.shutdown().await
}

#[tokio::test]
async fn output_batches_split_between_atomic_groups_and_reject_a_single_oversized_group()
-> tinybus::Result<()> {
    let sessions = Sessions::default();
    let handle = sessions.reserve()?.handle;
    let lease = sessions.lease(&handle)?;
    let group = vec![LiveOutput::Persist {
        role: tinyvoice_bus::live::TranscriptRole::User,
        text: "x".repeat(600_000),
    }];
    lease
        .outputs
        .send(group.clone())
        .await
        .map_err(|_| unavailable())?;
    lease
        .outputs
        .send(group.clone())
        .await
        .map_err(|_| unavailable())?;
    let first = sessions.read(read_request(&handle, None)).await?;
    assert_eq!(first.outputs, group);
    let second = sessions
        .read(read_request(&handle, Some(first.batch)))
        .await?;
    assert_eq!(second.outputs, group);
    lease
        .outputs
        .send(vec![LiveOutput::Persist {
            role: tinyvoice_bus::live::TranscriptRole::User,
            text: "\0".repeat(MAX_BATCH_BYTES),
        }])
        .await
        .map_err(|_| unavailable())?;
    assert!(
        sessions
            .read(read_request(&handle, Some(second.batch)))
            .await
            .is_err()
    );
    sessions.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn live_admission_rejects_changed_expired_and_oversized_inputs_before_connecting()
-> anyhow::Result<()> {
    use tinyvoice_bus::live::transport::{LiveBindTransportRequest, LiveTransportPort};
    let bus = tinybus::transport::memory::MemoryBus::new();
    tinybus::broker::Broker::new().spawn(bus.clone());
    let connection = tinybus::Connection::connect(bus.connect().await?).await?;
    let sessions = Sessions::with_connection(&connection);
    let mut request: LiveStartRequest = serde_json::from_str(include_str!("fixtures/start.json"))?;
    request.handle = sessions.reserve()?.handle;
    let mut oversized = request.clone();
    oversized.configuration.system_instruction = Some("x".repeat(MAX_BATCH_BYTES));
    assert!(sessions.start(oversized).is_err());
    assert_eq!(sessions.start(request.clone())?.state, LiveState::Starting);
    assert_eq!(sessions.start(request.clone())?.state, LiveState::Starting);
    let mut changed = request.clone();
    changed.thread_id = "changed".into();
    assert!(sessions.start(changed).is_err());
    let bind = LiveBindTransportRequest {
        handle: request.handle.clone(),
        port: LiveTransportPort {
            bus_name: "ai.test.Transport".into(),
            object_path: "/test/Transport".into(),
            context_token: "known".into(),
        },
    };
    assert!(sessions.bind_transport(bind.clone()).is_err());
    sessions.lease(&request.handle)?.cancel();
    // Cancel before yielding; the scripted connection URL is never opened.
    assert!(sessions.release(request.handle.clone()).await.is_err());
    request.handle = sessions.reserve()?.handle;
    let mut bind = bind;
    bind.handle = request.handle.clone();
    bind.port.context_token = "x".repeat(8193);
    assert!(sessions.bind_transport(bind.clone()).is_err());
    bind.port.context_token = "known".into();
    bind.port.object_path = "invalid path".into();
    assert!(sessions.bind_transport(bind).is_err());
    tokio::time::advance(std::time::Duration::from_mins(1)).await;
    assert!(sessions.start(request.clone()).is_err());
    sessions.release(request.handle).await?;
    Ok(())
}

/// Script the module's output consumer disappearing while a provider is active.
pub(in crate::service::live) async fn close_output_reader(lease: &Lease) {
    lease.reader.lock().await.rx.close();
}

fn poison<T>(lock: &Mutex<T>) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = lock.lock();
        std::panic::resume_unwind(Box::new("fixture poison"));
    }));
}

pub(in crate::service::live) fn poison_phase(lease: &Lease) {
    poison(&lease.phase);
}

fn fails_with<T>(result: tinybus::Result<T>, message: &str) -> bool {
    result
        .err()
        .is_some_and(|error| error.to_string().contains(message))
}

#[tokio::test]
async fn poisoned_session_state_is_reported_unavailable_without_recovery() -> tinybus::Result<()> {
    let sessions = Sessions::default();
    let handle = sessions.reserve()?.handle;
    let lease = sessions.lease(&handle)?;
    poison_phase(&lease);
    assert!(fails_with(
        ensure_manual_transport(&lease),
        "live session state is unavailable"
    ));
    let send = send_lease(
        &lease,
        LiveSendRequest {
            handle: handle.clone(),
            command: LiveCommand::Text { text: "hi".into() },
        },
    )
    .await;
    assert!(fails_with(send, "live session state is unavailable"));
    poison(&sessions.leases);
    assert!(fails_with(
        sessions.lease(&handle),
        "live session state is unavailable"
    ));
    Ok(())
}

#[tokio::test]
async fn input_before_the_native_session_starts_is_refused() -> tinybus::Result<()> {
    let sessions = Sessions::default();
    let handle = sessions.reserve()?.handle;
    let lease = sessions.lease(&handle)?;
    let send = send_lease(
        &lease,
        LiveSendRequest {
            handle,
            command: LiveCommand::Text { text: "hi".into() },
        },
    )
    .await;
    assert!(fails_with(send, "live session is not running"));
    Ok(())
}
