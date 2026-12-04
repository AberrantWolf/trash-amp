//! Decoder, queue and output lifecycle share one worker, keeping all device work off the UI.
use super::*;
use crate::output::Backend;
use std::time::{Duration, Instant};

const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(3);
/// First reopen after a dropped connection; a cell handoff often recovers at once.
const RECONNECT_FIRST: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(8);

/// A track whose connection dropped, waiting to reopen at the same frame.
struct Reconnect {
    track: usize,
    at: Instant,
    delay: Duration,
}

/// Network loss is retried in place; only unreadable media skips to the next track.
fn connection_lost(resolver: Option<&dyn MediaResolver>, track: &Track) -> bool {
    matches!(track.access, MediaAccess::Managed { .. })
        && resolver.is_some_and(|resolver| resolver.connection_lost(track))
}

fn schedule_reconnect(
    reconnect: &mut Option<Reconnect>,
    track: usize,
    shared: &Shared,
    errors: &mpsc::Sender<PlayerEvent>,
) {
    let delay = match reconnect.as_ref().filter(|r| r.track == track) {
        Some(previous) => (previous.delay * 2).min(RECONNECT_MAX),
        None => {
            let _ = errors.send(PlayerEvent::ConnectionLost {
                sequence: shared.sequence.load(Ordering::Acquire),
                index: track,
            });
            RECONNECT_FIRST
        }
    };
    *reconnect = Some(Reconnect {
        track,
        at: Instant::now() + delay,
        delay,
    });
}

pub(super) fn run<B: Backend>(
    rx: mpsc::Receiver<Command>,
    errors: mpsc::Sender<PlayerEvent>,
    shared: Arc<Shared>,
    resolver: Option<Arc<dyn MediaResolver>>,
    mut backend: B,
) {
    let mut output: Option<output::Output<B::Stream>> = None;
    let mut rate = shared.sample_rate.load(Ordering::Relaxed).max(44_100);
    let mut next_retry = Instant::now();
    let mut next_check = Instant::now();
    let mut callbacks = 0;
    let mut last_callback = Instant::now();
    let mut tracks: Vec<Track> = vec![];
    let mut failed_tracks = Vec::<amp_core::ItemId>::new();
    let mut index = 0;
    let mut reader: Option<Converted> = None;
    let mut reader_revision = 0;
    let mut position = 0;
    let mut generation = 0;
    let mut pending = None;
    let mut exhausted = true;
    let mut completed = false;
    let mut sequence_start = 0;
    let mut resume_on_append = false;
    let mut queued_command = None;
    // Mirror at most one device buffer on the decoder worker. Keeping the last
    // capacity frames always includes every frame still pending in the ring,
    // without sharing its consumer or adding locks/work to the render callback.
    let mut resume_buffer = VecDeque::<Frame>::new();
    let mut paused_output = false;
    let mut reconnect: Option<Reconnect> = None;
    let mut startup_at: Option<Instant> = None;
    while !shared.shutdown.load(Ordering::Relaxed) {
        let now = Instant::now();
        let lost = output.as_ref().is_some_and(|current| {
            let count = current.health.callbacks.load(Ordering::Relaxed);
            if count != callbacks {
                callbacks = count;
                last_callback = now;
            }
            let changed = if current.running && now >= next_check {
                next_check = now + RETRY_INTERVAL;
                backend.default_key().ok().as_ref() != Some(&current.key)
            } else {
                false
            };
            current.health.failed.load(Ordering::Acquire)
                || (current.running && now.duration_since(last_callback) >= CALLBACK_TIMEOUT)
                || changed
        });
        if lost {
            resume_on_append = false;
            shared.playing.store(false, Ordering::Relaxed);
            if let Some(current) = output.take() {
                current.health.failed.store(true, Ordering::Release);
                drop(current);
            }
            if let Some(resolver) = &resolver {
                resolver.cancel();
            }
            shared.level.store(0, Ordering::Relaxed);
            shared.output_state.store(2, Ordering::Release);
            let _ = errors.send(PlayerEvent::OutputUnavailable("Audio output disconnected or changed. Playback paused; reconnecting to the default output…".into()));
            reader = None;
            pending = None;
            resume_buffer.clear();
            paused_output = false;
            // Back off even when a device opens successfully but immediately fails.
            next_retry = next_retry.max(now);
        }
        if output.is_none()
            && now >= next_retry
            && (shared.playing.load(Ordering::Relaxed) || !backend.release_when_paused())
        {
            next_retry = now + RETRY_INTERVAL;
            let open_started = Instant::now();
            match backend.open(shared.clone()) {
                Ok(mut current) => {
                    log::info!(
                        "audio output opened: rate={} resumed={} in {}ms",
                        current.rate,
                        paused_output,
                        open_started.elapsed().as_millis()
                    );
                    if paused_output
                        && rate == current.rate
                        && resume_buffer.len() <= current.producer.slots()
                    {
                        // Restore PCM before starting the device, then continue
                        // decoding exactly where read-ahead stopped. The callback
                        // can play this runway even if the next read blocks.
                        for frame in &resume_buffer {
                            let _ = current.producer.push(*frame);
                        }
                    } else {
                        // A route/sample-rate change or transport edit invalidates
                        // output-rate PCM. Rebuild from the exact audible clock.
                        index = shared.track.load(Ordering::Relaxed);
                        position = scale_frame(
                            shared.position.load(Ordering::Relaxed),
                            rate,
                            current.rate,
                        );
                        rate = current.rate;
                        shared.sample_rate.store(rate, Ordering::Release);
                        shared.position.store(position, Ordering::Relaxed);
                        generation += 1;
                        shared.generation.store(generation, Ordering::Release);
                        reader = None;
                        pending = None;
                        exhausted = index >= tracks.len();
                        resume_buffer.clear();
                    }
                    paused_output = false;
                    callbacks = current.health.callbacks.load(Ordering::Relaxed);
                    last_callback = now;
                    next_check = now + RETRY_INTERVAL;
                    output = Some(current);
                    if shared.output_state.swap(1, Ordering::AcqRel) == 2 {
                        let _ = errors.send(PlayerEvent::OutputRecovered);
                    }
                }
                Err(error) => {
                    if shared.output_state.swap(2, Ordering::AcqRel) != 2 {
                        let _ = errors.send(PlayerEvent::OutputUnavailable(format!(
                            "Audio output unavailable: {error:#}. Reconnecting automatically…"
                        )));
                    }
                }
            }
        }
        // Device setup may have blocked while the caller closed the player.
        if shared.shutdown.load(Ordering::Relaxed) {
            break;
        }
        while let Some(command) = queued_command.take().or_else(|| rx.try_recv().ok()) {
            // Fence the audible clock through policy evaluation and generation
            // installation. The device callback uses a single nonblocking CAS.
            let _clock = ClockGuard::lock(&shared.clock_writer);
            let mut requested_frame = 0;
            let mut reset = true;
            let mut replaced = None;
            let mut edited = None;
            if !matches!(&command, Command::Append(..)) {
                resume_on_append = false;
            }
            match command {
                Command::Shutdown => return,
                Command::Edit(edit, sequence, reply) => {
                    let audible = shared.track.load(Ordering::Relaxed);
                    let (updated, start) = edit(audible);
                    index = start.unwrap_or(audible);
                    if start.is_some() {
                        sequence_start = index;
                    }
                    if start.is_none() {
                        requested_frame = shared.position.load(Ordering::Relaxed);
                    } else {
                        shared.playing.store(true, Ordering::Relaxed);
                    }
                    tracks = updated;
                    replaced = Some(sequence);
                    edited = Some(reply);
                }
                Command::Replace(t, start, sequence) => {
                    failed_tracks.clear();
                    replaced = Some(sequence);
                    sequence_start = start;
                    if t.is_empty() {
                        tracks.clear();
                        index = 0;
                        shared.playing.store(false, Ordering::Relaxed);
                    } else {
                        let mut policy = QueueState::new();
                        let transition = match policy.replace(queue_tracks(&t, rate, None), start) {
                            Ok(transition) => transition,
                            Err(error) => {
                                let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                                continue;
                            }
                        };
                        tracks = t;
                        index = transition
                            .position
                            .expect("replacement has a track")
                            .track_key;
                        shared.playing.store(true, Ordering::Relaxed);
                    }
                }
                Command::Toggle(revision) => {
                    let playing = !shared.playing.load(Ordering::Relaxed);
                    shared.playing.store(playing, Ordering::Relaxed);
                    reset = playing && completed;
                    if reset {
                        index = sequence_start;
                    }
                    let _ = shared.transport.fetch_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |state| (state >> 1 == revision).then_some(state & !1),
                    );
                }
                Command::SetPlaying(playing, revision) => {
                    shared.playing.store(playing, Ordering::Relaxed);
                    reset = playing && completed;
                    if reset {
                        index = sequence_start;
                    }
                    let _ = shared.transport.fetch_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |state| (state >> 1 == revision).then_some(state & !1),
                    );
                }
                Command::Seek(seconds) => {
                    let s = if seconds.is_finite() {
                        (seconds.max(0.0) * f64::from(rate)).round() as u64
                    } else {
                        0
                    };
                    let mut policy = match restore_audible_queue(&tracks, &shared, rate, generation)
                    {
                        Ok(policy) => policy,
                        Err(error) => {
                            let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                            continue;
                        }
                    };
                    let transition = match policy.seek(Generation(generation), s) {
                        Ok(transition) => transition,
                        Err(error) => {
                            let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                            continue;
                        }
                    };
                    let position = transition.position.expect("seek retains current track");
                    index = position.track_key;
                    requested_frame = position.frame;
                }
                Command::Next => {
                    let mut policy = match restore_audible_queue(&tracks, &shared, rate, generation)
                    {
                        Ok(policy) => policy,
                        Err(error) => {
                            let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                            continue;
                        }
                    };
                    index = policy
                        .next_track()
                        .ok()
                        .and_then(|transition| transition.position)
                        .map_or(tracks.len(), |position| position.track_key);
                }
                Command::Previous => {
                    let mut policy = match restore_audible_queue(&tracks, &shared, rate, generation)
                    {
                        Ok(policy) => policy,
                        Err(error) => {
                            let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                            continue;
                        }
                    };
                    let transition = match policy.previous_track() {
                        Ok(transition) => transition,
                        Err(error) => {
                            let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                            continue;
                        }
                    };
                    index = transition.position.expect("previous has a track").track_key;
                }
                Command::Truncate(len) => {
                    let mut policy = match restore_audible_queue(&tracks, &shared, rate, generation)
                    {
                        Ok(policy) => policy,
                        Err(error) => {
                            let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                            continue;
                        }
                    };
                    let transition = match policy.truncate(len) {
                        Ok(transition) => transition,
                        Err(error) => {
                            let _ = errors.send(PlayerEvent::PlaybackError(error.to_string()));
                            continue;
                        }
                    };
                    tracks.truncate(len);
                    if let Some(position) = transition.position {
                        index = position.track_key;
                        requested_frame = position.frame;
                    } else {
                        index = tracks.len();
                    }
                }
                Command::Append(t, continue_stream) => {
                    tracks.extend(t);
                    reset = false;
                    if exhausted && index < tracks.len() {
                        exhausted = false;
                        completed = false;
                        if continue_stream && resume_on_append {
                            shared.playing.store(true, Ordering::Relaxed);
                            resume_on_append = false;
                        }
                    }
                }
            }
            if !shared.playing.load(Ordering::Relaxed)
                && !reset
                && reader.as_ref().is_some_and(|r| r.reader.streamed)
            {
                reset = true;
                index = shared.track.load(Ordering::Relaxed);
                requested_frame = shared.position.load(Ordering::Relaxed);
            }
            if reset {
                completed = false;
                reconnect = None;
                resume_buffer.clear();
                paused_output = false;
                generation += 1;
                shared.generation.store(generation, Ordering::Release);
                shared.track.store(index, Ordering::Relaxed);
                position = requested_frame;
                shared.position.store(position, Ordering::Relaxed);
                pending = None;
                reader = None;
                exhausted = index >= tracks.len();
                if exhausted {
                    shared.playing.store(false, Ordering::Relaxed);
                    startup_at = None;
                } else if shared.playing.load(Ordering::Relaxed) {
                    startup_at = Some(Instant::now());
                } else {
                    startup_at = None;
                }
            }
            if let Some(sequence) = replaced {
                shared.sequence.store(sequence, Ordering::Release);
            }
            if let Some(reply) = edited {
                let _ = reply.send(tracks.clone());
            }
        }
        let Some(current) = output.as_mut() else {
            if !shared.playing.load(Ordering::Relaxed) && backend.release_when_paused() {
                // iOS has no device or session to monitor while idle. Native
                // controls still send commands directly and wake this wait.
                match rx.recv() {
                    Ok(command) => queued_command = Some(command),
                    Err(_) => break,
                }
                continue;
            }
            match rx.recv_timeout(next_retry.saturating_duration_since(Instant::now())) {
                Ok(command) => queued_command = Some(command),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            continue;
        };
        let playing = shared.playing.load(Ordering::Relaxed);
        if current.running != playing {
            let toggle_started = Instant::now();
            if let Err(error) = backend.set_playing(&mut current.stream, playing) {
                current.health.failed.store(true, Ordering::Release);
                let _ = errors.send(PlayerEvent::PlaybackError(format!(
                    "Cannot change audio output playback: {error:#}"
                )));
                continue;
            }
            if playing {
                log::info!(
                    "audio output started in {}ms",
                    toggle_started.elapsed().as_millis()
                );
            }
            current.running = playing;
            // A deliberate pause is not a stalled device. Give a resumed stream
            // a fresh watchdog window, including after iOS suspends the app.
            callbacks = current.health.callbacks.load(Ordering::Relaxed);
            last_callback = Instant::now();
            next_check = last_callback;
        }
        if !playing {
            shared.level.store(0, Ordering::Relaxed);
            if backend.release_when_paused() {
                // The audio unit/observers/session go away, but PCM and decoder
                // state stay in memory. The provider's current-thread reader
                // performs no work until decoding resumes.
                drop(output.take());
                {
                    let _clock = ClockGuard::lock(&shared.clock_writer);
                    let audible_track = shared.track.load(Ordering::Relaxed);
                    let audible_frame = shared.position.load(Ordering::Relaxed);
                    resume_buffer.retain(|frame| {
                        frame.generation == generation
                            && (frame.track > audible_track
                                || (frame.track == audible_track
                                    && frame.position >= audible_frame))
                    });
                }
                paused_output = true;
                next_retry = Instant::now();
                continue;
            }
            // Keep decoded frames and the exact audible clock. Commands wake
            // immediately; only check asynchronous device failures once/second.
            match rx.recv_timeout(RETRY_INTERVAL) {
                Ok(command) => queued_command = Some(command),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            continue;
        }
        let input_revision = shared.input_revision.load(Ordering::Acquire);
        if shared.input_changes.load(Ordering::Acquire) > 0 {
            match rx.recv_timeout(Duration::from_millis(1)) {
                Ok(command) => queued_command = Some(command),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            continue;
        }
        let producer = &mut current.producer;
        if !exhausted
            && shared.playing.load(Ordering::Relaxed)
            && reader.is_none()
            && pending.is_none()
        {
            if let Some(wait) = reconnect.as_ref().filter(|r| r.track == index)
                && let Some(remaining) = wait.at.checked_duration_since(Instant::now())
            {
                // Keep taking commands (Next, seek, pause) and watching the
                // output while the network is away; buffered audio keeps playing.
                match rx.recv_timeout(remaining.min(RETRY_INTERVAL)) {
                    Ok(command) => queued_command = Some(command),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                continue;
            }
            if let Some(track) = tracks.get(index) {
                reader_revision = input_revision;
                let open_started = Instant::now();
                match Converted::new(track, position, rate, resolver.as_deref()) {
                    Ok(r) => {
                        log::info!(
                            "track reader ready: index={} resampled={} in {}ms",
                            index,
                            r.resampler.is_some(),
                            open_started.elapsed().as_millis()
                        );
                        if failed_tracks.contains(&track.id) {
                            failed_tracks.retain(|id| id != &track.id);
                            let _ = errors.send(PlayerEvent::TrackPlayable {
                                sequence: shared.sequence.load(Ordering::Acquire),
                                index,
                            });
                        }
                        reader = Some(r);
                    }
                    Err(e) => {
                        if shared.shutdown.load(Ordering::Acquire) {
                            return;
                        }
                        if shared.input_revision.load(Ordering::Acquire) != reader_revision {
                            queued_command = rx.recv().ok();
                            if queued_command.is_none() {
                                return;
                            }
                            continue;
                        }
                        if connection_lost(resolver.as_deref(), track) {
                            schedule_reconnect(&mut reconnect, index, &shared, &errors);
                            continue;
                        }
                        reconnect = None;
                        if !failed_tracks.contains(&track.id) {
                            failed_tracks.push(track.id.clone());
                        }
                        let _ = errors.send(PlayerEvent::TrackUnplayable {
                            sequence: shared.sequence.load(Ordering::Acquire),
                            index,
                            reason: format!("{e:#}"),
                        });
                        index += 1;
                        position = 0;
                        // Keep accepted PCM and continue preparing later tracks.
                        continue;
                    }
                }
            } else {
                exhausted = true;
            }
        }
        if exhausted || !shared.playing.load(Ordering::Relaxed) || producer.slots() == 0 {
            if exhausted
                && producer.slots() == producer.buffer().capacity()
                && shared.playing.swap(false, Ordering::Relaxed)
            {
                resume_on_append = true;
                completed = true;
            }
            thread::sleep(Duration::from_millis(3));
            continue;
        }
        if pending.is_none()
            && let Some(r) = reader.as_mut()
        {
            let decode_started = startup_at.map(|_| Instant::now());
            match r.next() {
                Ok(Some(samples)) => {
                    if let (Some(started), Some(decode_started)) =
                        (startup_at.take(), decode_started)
                    {
                        log::info!(
                            "first audio frame ready: index={} first_decode={}ms total_startup={}ms",
                            index,
                            decode_started.elapsed().as_millis(),
                            started.elapsed().as_millis()
                        );
                    }
                    // A reopen only counts once audio flows again, so a flapping
                    // connection keeps backing off instead of restarting at once.
                    if reconnect.take().is_some() {
                        let _ = errors.send(PlayerEvent::ConnectionRestored {
                            sequence: shared.sequence.load(Ordering::Acquire),
                            index,
                        });
                    }
                    pending = Some(Frame {
                        samples,
                        generation,
                        track: index,
                        position,
                    });
                    position += 1;
                }
                Ok(None) => {
                    index += 1;
                    position = 0;
                    reader = None;
                    reconnect = None;
                }
                Err(e) => {
                    if shared.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    if shared.input_revision.load(Ordering::Acquire) != reader_revision {
                        reader = None;
                        queued_command = rx.recv().ok();
                        if queued_command.is_none() {
                            return;
                        }
                        continue;
                    }
                    if tracks
                        .get(index)
                        .is_some_and(|track| connection_lost(resolver.as_deref(), track))
                    {
                        // `position` is the next undelivered frame, so the
                        // reopened input continues exactly where this one stopped.
                        reader = None;
                        schedule_reconnect(&mut reconnect, index, &shared, &errors);
                        continue;
                    }
                    if let Some(track) = tracks.get(index)
                        && !failed_tracks.contains(&track.id)
                    {
                        failed_tracks.push(track.id.clone());
                    }
                    let _ = errors.send(PlayerEvent::TrackUnplayable {
                        sequence: shared.sequence.load(Ordering::Acquire),
                        index,
                        reason: format!("{e:#}"),
                    });
                    index += 1;
                    position = 0;
                    reader = None;
                }
            }
        }
        if let Some(frame) = pending.take() {
            match producer.push(frame) {
                Ok(()) if backend.release_when_paused() => {
                    let capacity = producer.buffer().capacity();
                    if resume_buffer.len() == capacity {
                        resume_buffer.pop_front();
                    }
                    resume_buffer.push_back(frame);
                }
                Ok(()) => {}
                Err(rtrb::PushError::Full(frame)) => pending = Some(frame),
            }
        }
    }
}
