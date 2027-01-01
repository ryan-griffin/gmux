//! Poll PTYs, frontend traffic, control requests, and save completions.
use super::*;
use crate::persistence::SaveMode;

/// Pause after a failed accept, which usually means no descriptor is free.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Run without initializing GTK or creating a graphics context.
pub fn run() -> anyhow::Result<()> {
    let path = gmux_platform::unix::ipc::socket_path();
    let storage = storage::DaemonStorage::acquire(&path)?;
    // Blocking these signals before spawning shells lets signalfd wake the poll loop.
    // Child shells clear their signal mask before exec.
    let mut mask = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    unsafe {
        libc::sigemptyset(&mut mask);
        for signal in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT] {
            libc::sigaddset(&mut mask, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
    }
    let signal_fd = unsafe { libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
    anyhow::ensure!(signal_fd >= 0, "Could not create signal descriptor");
    let signal_fd = unsafe { OwnedFd::from_raw_fd(signal_fd) };
    let wake = gmux_platform::unix::ipc::Wake::new()?;
    let media = crate::engine::kitty_media::enabled()
        .then(|| crate::engine::kitty_media::Loader::new(wake.clone()))
        .transpose()?;
    let server = gmux_platform::unix::ipc::Server::start_at(path.clone(), wake.clone())?;
    storage.record_control(&path)?;
    let stream_path = gmux_platform::unix::ipc::companion_path(".stream");
    let (listener, _cleanup) = gmux_platform::unix::ipc::bind_socket(stream_path)?;
    let remote_config = storage::load("remote-access.json")?;
    let mut daemon = Daemon::new(media, wake.clone())?;
    let (dispatch, incoming) = network::Dispatch::new(wake.clone(), server.admission.clone());
    daemon.remote_access = remote_access::RemoteAccess::start(daemon.id, dispatch, remote_config);
    let mut persistence = Worker::new(wake.clone());
    let mut id_worker = IdWorker::new(daemon.ids.path().to_owned(), daemon.id, wake.clone());
    // Optional cache cleanup must not rewrite execution.json during startup.
    persistence.submit(Save::Prune, SaveMode::Explicit)?;
    let mut saving: Option<PendingControl> = None;
    let mut waiting_ids: Option<WaitingControl> = None;
    let mut launching: Vec<LaunchingControl> = Vec::new();
    let mut controls = VecDeque::new();
    let mut control_pending = false;
    let mut remote_turn = false;
    let mut next_metadata = Instant::now();
    let mut next_held = Instant::now();
    let mut accept_retry: Option<Instant> = None;
    let mut quit_at = None;
    let mut fds = Vec::new();
    let mut pane_indices = Vec::new();
    let mut frontend_indices = Vec::new();
    let mut ready = gmux_platform::work::Queue::default();
    let mut frontend_ready = gmux_platform::work::Queue::default();
    let mut exited = Vec::new();
    let mut metadata_pending = HashSet::new();
    let mut compression_budget = crate::compression::CompressionBudget::new(Instant::now());
    loop {
        daemon.maintain_clipboard();
        let now = Instant::now();
        if quit_at.is_some_and(|deadline| now >= deadline) {
            break;
        }
        if daemon.quitting && saving.is_none() && quit_at.is_none() {
            quit_at = Some(now + Duration::from_millis(100));
        }
        let readiness_cost = profile::scope(
            profile::Stage::Readiness,
            daemon.sessions.len() + daemon.frontends.len(),
        );
        fds.clear();
        fds.extend([
            libc::pollfd {
                fd: if accept_retry.is_some_and(|retry| now < retry) {
                    -1
                } else {
                    listener.as_raw_fd()
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signal_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ]);
        let git_index = daemon
            .git
            .as_ref()
            .and_then(crate::branch::Service::fd)
            .map(|fd| {
                let index = fds.len();
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                index
            });
        frontend_indices.clear();
        for (&id, frontend) in &daemon.frontends {
            let index = fds.len();
            fds.push(libc::pollfd {
                fd: if frontend.poll_events() == 0 {
                    -1
                } else {
                    frontend.socket.as_raw_fd()
                },
                events: frontend.poll_events(),
                revents: 0,
            });
            frontend_indices.push((id, index));
        }
        pane_indices.clear();
        for (&id, session) in &daemon.sessions {
            if let Some((fd, events)) = session.poll_fd() {
                pane_indices.push((id, fds.len()));
                fds.push(libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                });
            }
        }
        let waits_index = fds.len();
        fds.extend(daemon.waits.poll_fds());
        drop(readiness_cost);
        let deadline_cost = profile::scope(
            profile::Stage::Deadlines,
            daemon.sessions.len() + daemon.frontends.len(),
        );
        let attached = daemon.frontends.values().any(|f| f.attached);
        if !attached {
            daemon.password_poll = None;
        }
        let held = daemon.sessions.values().any(TerminalSession::render_held);
        let compression_deadline = daemon
            .sessions
            .values()
            .filter_map(TerminalSession::compression_deadline)
            .min();
        let reaper_deadline = daemon.reapers.deadline();
        let mut deadline = quit_at;
        for next in [
            reaper_deadline,
            daemon.clipboard_deadline(),
            daemon
                .frontends
                .values()
                .filter_map(Frontend::output_deadline)
                .min(),
            (!ready.is_empty() || !frontend_ready.is_empty() || control_pending).then_some(now),
            daemon
                .sessions
                .values()
                .any(TerminalSession::needs_output_poll)
                .then_some(now),
            (saving.is_none() && waiting_ids.is_none() && !controls.is_empty()).then_some(now),
            // Socket readiness cannot report commands already read into userspace.
            daemon
                .frontends
                .values()
                .any(Frontend::input_pending)
                .then_some(now),
            accept_retry.filter(|retry| now < *retry),
            attached.then_some(next_metadata),
            daemon.password_poll,
            daemon.next_update(),
            compression_budget
                .deadline(compression_deadline)
                .filter(|_| !daemon.quitting),
            daemon
                .sessions
                .values()
                .filter_map(|session| {
                    [
                        session.progress_deadline(),
                        session.graphics_deadline(),
                        session.kitty_media_deadline(),
                    ]
                    .into_iter()
                    .flatten()
                    .min()
                })
                .min(),
            held.then_some(next_held),
            daemon.waits.deadline(),
            daemon
                .git
                .as_ref()
                .and_then(crate::branch::Service::next_retry),
        ]
        .into_iter()
        .flatten()
        {
            deadline = Some(deadline.map_or(next, |current| current.min(next)));
        }
        drop(deadline_cost);
        let timeout = poll_timeout(deadline, Instant::now());
        let result = unsafe {
            libc::ppoll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                timeout
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
                std::ptr::null(),
            )
        };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        daemon.waits.disconnect(&fds[waits_index..]);
        if fds[0].revents & libc::POLLIN != 0 {
            for _ in 0..8 {
                match listener.accept() {
                    Ok((socket, _)) => {
                        accept_retry = None;
                        if daemon.admit_frontend(socket)? {
                            next_metadata = Instant::now();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => {
                        // Running out of descriptors must not end the terminals. The
                        // caller stays queued, so pause instead of spinning on it.
                        if accept_retry.is_none() {
                            eprintln!("Could not accept a frontend: {error}");
                        }
                        accept_retry = Some(Instant::now() + ACCEPT_RETRY);
                        break;
                    }
                }
            }
        }
        if fds[1].revents & libc::POLLIN != 0 {
            wake.drain();
        }
        for (id, result) in persistence.results() {
            if saving.as_ref().is_some_and(|pending| pending.id() == id) {
                saving = saving
                    .take()
                    .unwrap()
                    .complete(&mut daemon, &persistence, result);
            } else if let Err(error) = result {
                eprintln!("Could not save layout: {error}");
            }
        }
        let mut child_event = false;
        if fds[2].revents & libc::POLLIN != 0 {
            loop {
                let mut info = unsafe { std::mem::zeroed::<libc::signalfd_siginfo>() };
                let n = unsafe {
                    libc::read(
                        signal_fd.as_raw_fd(),
                        (&mut info as *mut libc::signalfd_siginfo).cast(),
                        std::mem::size_of_val(&info),
                    )
                };
                if n <= 0 {
                    break;
                }
                if info.ssi_signo == libc::SIGCHLD as u32 {
                    child_event = true;
                } else {
                    daemon.quitting = true;
                }
            }
        }
        if daemon.quitting
            && let Some(waiting) = waiting_ids.take()
            && !waiting.cancelled()
        {
            waiting.fail(&daemon, "Daemon is shutting down".into());
        }
        if daemon.quitting {
            for launch in launching.drain(..) {
                launch.fail(&daemon, "Daemon is shutting down".into());
            }
            daemon.stop_waits();
        }
        for (requested, result) in id_worker.results() {
            match daemon.ids.complete_refill(requested, result) {
                Ok(()) => {
                    if let Some(waiting) = waiting_ids.take() {
                        if waiting.cancelled() {
                            continue;
                        }
                        apply_start_outcome(
                            waiting.retry(&mut daemon, &persistence),
                            &mut daemon,
                            &id_worker,
                            &mut saving,
                            &mut waiting_ids,
                            &mut launching,
                        );
                    }
                }
                Err(error) => {
                    if !daemon.ids.has_in_flight()
                        && let Some(waiting) = waiting_ids.take()
                    {
                        if !waiting.cancelled() {
                            waiting
                                .fail(&daemon, format!("Could not durably reserve IDs: {error}"));
                        }
                    } else {
                        eprintln!("Could not prefetch ID reservation: {error}");
                    }
                }
            }
        }
        let now = Instant::now();
        if child_event || reaper_deadline.is_some_and(|at| now >= at) {
            daemon.reapers.reap(now);
        }
        let input_cost = profile::scope(profile::Stage::Input, frontend_indices.len());
        for &(id, index) in &frontend_indices {
            daemon
                .frontends
                .get_mut(&id)
                .unwrap()
                .note_events(fds[index].revents);
            if fds[index].revents != 0 || daemon.frontends[&id].input_pending() {
                frontend_ready.push(id);
            }
        }
        let mut commands_budget = gmux_platform::work::Budget::new(Duration::from_millis(2), 8);
        while !frontend_ready.is_empty() && commands_budget.take() {
            let id = frontend_ready.pop().unwrap();
            let Some(mut frontend) = daemon.frontends.remove(&id) else {
                continue;
            };
            let mut connected = true;
            match frontend.requests() {
                Ok(requests) => {
                    for request in requests {
                        let pane = daemon.resolve_pane(request.pane).ok();
                        let attach = request.is_attach();
                        let clipboard_result = matches!(
                            &request.command,
                            transport::StreamCommand::ClipboardReadResult { .. }
                                | transport::StreamCommand::ClipboardReadData { .. }
                                | transport::StreamCommand::ClipboardReadEnd { .. }
                        );
                        if let Err(error) = daemon.input(id, &mut frontend, request) {
                            if attach || clipboard_result || frontend.output.closed() {
                                connected = false;
                                break;
                            }
                            if let Some(pane) = pane {
                                if frontend.pane_error(pane, error.to_string()).is_err() {
                                    connected = false;
                                    break;
                                }
                                daemon.changed.insert(pane);
                            } else {
                                eprintln!("Frontend command failed: {error}");
                            }
                        }
                    }
                }
                Err(_) => connected = false,
            }
            if connected {
                daemon.frontends.insert(id, frontend);
            } else {
                daemon.cancel_frontend_reads(id);
                daemon.git_dirty = true;
                daemon.sync_views(None);
            }
        }
        // A stop in the same poll turn must checkpoint the updated layout.
        if !daemon.acknowledged_exits.is_empty() {
            let acknowledged = std::mem::take(&mut daemon.acknowledged_exits);
            save_exits(&mut daemon, &persistence, acknowledged.into_iter());
        }
        drop(input_cost);
        let control_cost = profile::scope(profile::Stage::Control, 1);
        // Revoked or timed-out remote requests release their payloads even
        // while a preceding durable save or ID refill is still pending.
        controls.retain(|request: &ControlRequest| !request.cancelled());
        if waiting_ids.as_ref().is_some_and(WaitingControl::cancelled) {
            waiting_ids = None;
        }
        // Finished launches change the layout, so they wait for a pending save.
        // Other commands run meanwhile, however long a shell takes to execute.
        for launch in std::mem::take(&mut launching) {
            if saving.is_some() || waiting_ids.is_some() {
                launching.push(launch);
                continue;
            }
            apply_start_outcome(
                launch.finish(&mut daemon, &persistence),
                &mut daemon,
                &id_worker,
                &mut saving,
                &mut waiting_ids,
                &mut launching,
            );
        }
        let mut control_budget = gmux_platform::work::Budget::new(Duration::from_millis(2), 32);
        while saving.is_none() && waiting_ids.is_none() && control_budget.take() {
            let Some(request) = controls.pop_front() else {
                break;
            };
            apply_start_outcome(
                PendingControl::start(request, &mut daemon, &persistence),
                &mut daemon,
                &id_worker,
                &mut saving,
                &mut waiting_ids,
                &mut launching,
            );
        }
        loop {
            if !control_budget.take() {
                // The wake may already be drained while requests remain in userspace.
                control_pending = true;
                break;
            }
            // Alternate sources so a saturated remote dispatch queue cannot
            // starve Unix control, or vice versa. Handoffs share this work budget.
            remote_turn = !remote_turn;
            let remote = if remote_turn {
                incoming.try_recv().ok()
            } else {
                None
            };
            let local = if remote.is_none() {
                server.receiver.try_recv().ok()
            } else {
                None
            };
            let remote = remote.or_else(|| {
                if local.is_none() {
                    incoming.try_recv().ok()
                } else {
                    None
                }
            });
            let request = if let Some(incoming) = remote {
                match incoming {
                    network::Incoming::Stream(stream) => {
                        if daemon.admit_remote(stream).unwrap_or(false) {
                            next_metadata = Instant::now();
                        }
                        continue;
                    }
                    network::Incoming::Control(request) => request,
                }
            } else if let Some(request) = local {
                let method = request.body["method"].as_str().unwrap_or("");
                if remote_access::RemoteAccess::handles(method) {
                    daemon.remote_access.handle(daemon.id, request);
                    continue;
                }
                let Some(request) = ControlRequest::decode(request, daemon.id) else {
                    continue;
                };
                request
            } else {
                control_pending = false;
                break;
            };
            if (saving.is_some() || waiting_ids.is_some() || !controls.is_empty())
                && request.body.operation.mutates_state()
                && !daemon.quitting
            {
                controls.push_back(request);
            } else {
                apply_start_outcome(
                    PendingControl::start(request, &mut daemon, &persistence),
                    &mut daemon,
                    &id_worker,
                    &mut saving,
                    &mut waiting_ids,
                    &mut launching,
                );
            }
        }
        drop(control_cost);
        let pty_cost = profile::scope(profile::Stage::Pty, daemon.sessions.len());
        let metadata_due =
            daemon.frontends.values().any(|f| f.attached) && Instant::now() >= next_metadata;
        for &(id, index) in &pane_indices {
            if fds[index].revents != 0 {
                ready.push(id);
            }
        }
        if metadata_due {
            metadata_pending.extend(daemon.sessions.keys().copied());
        }
        if child_event || metadata_due {
            for &id in daemon.sessions.keys() {
                ready.push(id);
            }
        }
        let timer_now = Instant::now();
        let held_due = timer_now >= next_held;
        for (&id, session) in &daemon.sessions {
            if (held_due && session.render_held())
                || session
                    .progress_deadline()
                    .is_some_and(|at| timer_now >= at)
                || session
                    .graphics_deadline()
                    .is_some_and(|at| timer_now >= at)
                || session.needs_output_poll()
                || session
                    .kitty_media_deadline()
                    .is_some_and(|at| timer_now >= at)
            {
                ready.push(id);
            }
        }
        if held_due {
            next_held = Instant::now() + Duration::from_millis(100);
        }
        exited.clear();
        let mut pty_budget = gmux_platform::work::Budget::new(Duration::from_millis(2), 32);
        while !ready.is_empty() && pty_budget.take() {
            let id = ready.pop().unwrap();
            let refresh_metadata = metadata_pending.remove(&id);
            let recipient = daemon.clipboard_recipient(id);
            let read_recipient = daemon.read_recipient(id);
            let Some(session) = daemon.sessions.get_mut(&id) else {
                continue;
            };
            session.set_read_enabled(read_recipient.is_some());
            let (update, clipboard) =
                session.poll_with_clipboard(recipient.is_some(), daemon.kitty_media.as_ref());
            session.set_read_enabled(false);
            let read = session.take_read_request();
            let resize = session.take_resize_request();
            if update.progress_changed || update.program_status_changed {
                daemon.metadata_changed.insert(id);
            }
            daemon.git_dirty |= update.directory_changed && daemon.git.is_some();
            if update.changed {
                daemon.changed.insert(id);
            } else if !update.graphics_changed.is_empty() {
                for frontend in daemon.frontends.values_mut().filter(|f| f.attached) {
                    frontend.redraw_graphics(id, &update.graphics_changed);
                }
            }
            for error in update.errors {
                daemon.errors.insert(id, error);
            }
            if refresh_metadata {
                session.refresh_directory();
                // This pane's periodic refresh may have yielded past the
                // broadcast that first marked its frontend metadata dirty.
                daemon.metadata_changed.insert(id);
                daemon.git_dirty |= daemon.git.is_some();
            }
            if update.closed {
                exited.push(id);
                daemon.changed.insert(id);
            }
            if !update.notifications.is_empty() {
                daemon.queue_notifications(id, update.notifications);
            }
            if !clipboard.is_empty()
                && let Some(recipient) = recipient
            {
                daemon.deliver_clipboard(recipient, clipboard);
            }
            if let Some(request) = read {
                daemon.admit_read(id, read_recipient, request);
            }
            if let Some((cols, rows)) = resize {
                daemon.request_window_resize(id, cols, rows);
            }
        }
        if metadata_due {
            daemon.git_dirty |= daemon.git.is_some();
            next_metadata = Instant::now() + Duration::from_secs(1);
        }
        daemon.poll_password_input();
        drop(pty_cost);
        daemon.sync_git();
        if let Some(git) = &mut daemon.git
            && (fds[1].revents != 0
                || git_index.is_some_and(|index| fds[index].revents != 0)
                || git.next_retry().is_some_and(|at| Instant::now() >= at))
        {
            git.poll();
        }
        if daemon.next_update().is_some_and(|at| Instant::now() >= at)
            || metadata_due
            || !exited.is_empty()
        {
            let mut budget = gmux_platform::work::Budget::new(Duration::from_millis(2), 64);
            daemon.updates_budgeted(metadata_due, &mut budget);
        } else {
            let mut budget = gmux_platform::work::Budget::new(Duration::from_millis(1), 16);
            daemon.flush_frontends_budgeted(&mut budget);
        }
        // Report commands that finished before removing panes that exited.
        daemon.advance_waits();
        save_exits(&mut daemon, &persistence, exited.drain(..));
        // The topology is unchanged, so this needs no new revision.
        if daemon.drop_cleared_checkpoints()
            && let Err(error) = persistence.submit(daemon.state_save(), SaveMode::Automatic)
        {
            eprintln!("Could not save layout after a clear: {error}");
        }
        daemon.sync_git();
        if daemon.frontends.is_empty() {
            daemon.changed.clear();
            daemon.metadata_changed.clear();
            daemon.errors.0.clear();
        }
        // Input, PTY reads, searches, frames, and teardown all take priority.
        // Observe activity once after all terminal access, including reads
        // that restore compressed history. Compression itself leaves the token
        // unchanged, so the next poll can use these cached deadlines.
        let compression_cost = profile::scope(profile::Stage::Compression, daemon.sessions.len());
        let now = Instant::now();
        if !daemon.quitting {
            let next = daemon
                .sessions
                .iter_mut()
                .filter_map(|(&id, session)| session.refresh_compression(now).map(|at| (id, at)))
                .min_by_key(|&(id, at)| (at, id));
            if let Some((id, at)) = next
                && compression_budget.ready(Some(at), now)
            {
                daemon.sessions.get_mut(&id).unwrap().compress();
                compression_budget.used(Instant::now());
            }
        }
        drop(compression_cost);
    }
    let mut shutdown = None;
    if !daemon.checkpointed {
        let mutation = daemon.shutdown();
        if let Some(warning) = mutation.value.warning {
            eprintln!("{warning}");
        }
        match mutation
            .effects
            .start(&mut daemon, &persistence, SaveMode::Explicit)
        {
            Progress::Saving(pending) => shutdown = Some(pending),
            Progress::Complete(Completion::SaveFailed(error)) => {
                eprintln!("Could not save during shutdown: {error}");
            }
            _ => unreachable!(),
        }
    }
    persistence.finish();
    id_worker.finish();
    for (id, result) in persistence.results() {
        if shutdown.as_ref().is_some_and(|pending| pending.id == id) {
            let Progress::Complete(completion) =
                shutdown
                    .take()
                    .unwrap()
                    .complete(&mut daemon, &persistence, result)
            else {
                unreachable!("Shutdown has only one save")
            };
            match completion {
                Completion::Saved => (),
                Completion::SavedWithWarning(warning) => {
                    eprintln!("Shutdown checkpoint: {warning}")
                }
                Completion::SaveFailed(error) => {
                    eprintln!("Could not save during shutdown: {error}")
                }
                Completion::Scrollback(_) => unreachable!(),
            }
        } else if let Err(error) = result {
            eprintln!("Could not save layout during shutdown: {error}");
        }
    }
    profile::finish();
    Ok(())
}

fn apply_start_outcome(
    outcome: StartOutcome,
    daemon: &mut Daemon,
    id_worker: &IdWorker,
    saving: &mut Option<PendingControl>,
    waiting_ids: &mut Option<WaitingControl>,
    launching: &mut Vec<LaunchingControl>,
) {
    match outcome {
        StartOutcome::Complete => {}
        StartOutcome::Saving(pending) => *saving = Some(pending),
        StartOutcome::Launching(launch) => launching.push(launch),
        StartOutcome::WaitingForIds(waiting) => {
            match daemon.ids.request_refill(waiting.count(), id_worker) {
                Ok(()) => *waiting_ids = Some(waiting),
                Err(error) => {
                    waiting.fail(daemon, format!("Could not durably reserve IDs: {error}"))
                }
            }
        }
    }
    daemon.ids.maybe_prefetch(id_worker);
}

fn save_exits(daemon: &mut Daemon, persistence: &Worker, exited: impl Iterator<Item = u64>) {
    let mutation = daemon.process_exits(exited);
    if let Progress::Complete(Completion::SaveFailed(error)) =
        mutation
            .effects
            .start(daemon, persistence, SaveMode::Automatic)
    {
        eprintln!("Could not save layout after process exit: {error}");
    }
}
