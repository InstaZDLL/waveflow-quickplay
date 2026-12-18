//! The decoder thread: blocks on the command channel when idle, owns the
//! open `ActiveStream` (waveflow-core's, the decoding the desktop engine
//! plays through) and the producer half of the ring while a track plays,
//! and polls commands between packets so pause / seek / stop stay
//! responsive. Reports back through [`EventSink`] rather than Tauri events.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError};
use rtrb::Producer;

use super::bitrate::BitrateMeter;
use super::engine::{AudioCmd, EngineEvent};
use super::output::RING_CAPACITY;
use super::spectrum::SpectrumAnalyzer;
use super::state::{PlayerState, SharedPlayback};
use waveflow_core::playback::channels::ChannelLayout;
use waveflow_core::playback::replay_gain::TrackGain;
use waveflow_core::playback::stream::ActiveStream;

/// The speakers of the default output, which cpal opens in shared mode:
/// on Windows and macOS the mix format's channels in WAVE order, on Linux
/// an ALSA PCM's default order (rear pair before the centre and the LFE),
/// as WaveFlow's engine takes them for the same outputs.
fn output_layout(channels: usize) -> ChannelLayout {
    if cfg!(target_os = "linux") {
        ChannelLayout::alsa_default(channels)
    } else {
        ChannelLayout::from_count(channels)
    }
}

/// Where the decoder's events go, plus a wake-up for the UI loop (egui
/// repaints only when asked; the engine asks).
#[derive(Clone)]
pub struct EventSink {
    tx: Sender<EngineEvent>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl EventSink {
    pub fn new(tx: Sender<EngineEvent>, notify: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { tx, notify }
    }

    pub fn emit(&self, event: EngineEvent) {
        let _ = self.tx.send(event);
        (self.notify)();
    }
}

/// Longest the decoder waits for the callback to empty the ring before
/// giving up on a flush — a stalled device must not hang the thread.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Longest a finished track waits for its tail to play out.
const TAIL_TIMEOUT: Duration = Duration::from_secs(5);

/// FIR length for the DSD → PCM converter: the desktop's default (its
/// "standard" DSD precision; 1024 and 2048 are its higher settings). A
/// 64-tap filter, one output period long, lets the DSD shaping noise
/// through as a steady hiss: measured on a DSD64 file at 44.1 kHz, the
/// 15–22 kHz band sits at −85 dB with 64 taps and at −115 dB with 256,
/// for a fifth more decoding time.
const DSD_TAPS: usize = 256;

/// Open `path` through waveflow-core's player decoding. The library
/// identifiers of that call (track id, duration, source) are the desktop's
/// and stay empty here: the length comes from the container instead
/// (`container_duration_ms`). No ReplayGain and no DoP, both out of
/// QuickPlay's scope.
///
/// A file on a network share is read ahead on a thread of core's own
/// (`playback::read_ahead`): the open waits for the header only, the
/// decoder reads as the transfer goes, and dropping the stream stops it.
fn open_stream(path: &Path) -> Result<ActiveStream, String> {
    ActiveStream::open(
        path,
        0,
        0,
        String::new(),
        None,
        TrackGain::default(),
        DSD_TAPS,
        false,
    )
}

/// A position kept within the track: at most its last millisecond when
/// the container gives a length, as asked otherwise.
fn clamp_to_track(ms: u64, duration_ms: Option<u64>) -> u64 {
    match duration_ms {
        Some(d) if d > 0 => ms.min(d.saturating_sub(1)),
        _ => ms,
    }
}

/// How an open that is under way ended.
// One value per open, consumed at once: not worth a box for the stream.
#[allow(clippy::large_enum_variant)]
enum Opened {
    Stream(Result<ActiveStream, String>),
    /// Stop, a new load or a shutdown arrived first; the open goes on
    /// alone and its stream is dropped when it is done, which also ends
    /// a network transfer it started.
    Abandoned(Option<AudioCmd>),
}

/// Open `path` on a helper thread while this one keeps answering
/// commands: a stalled network share or a disk spinning up can hold an
/// open for seconds, and Stop or Shutdown must not wait for it. Pause,
/// Resume and Seek that arrive meanwhile are folded into how the track
/// starts (`autoplay`, `start_ms`), as they would have taken effect right
/// after the open before.
fn open_while_listening(
    cmd_rx: &Receiver<AudioCmd>,
    shared: &SharedPlayback,
    path: &Path,
    autoplay: &mut bool,
    start_ms: &mut u64,
) -> Opened {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let open_path = path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("quickplay-audio-open".into())
        .spawn(move || {
            let _ = tx.send(open_stream(&open_path));
        });
    if let Err(err) = spawned {
        return Opened::Stream(Err(format!("open thread: {err}")));
    }
    loop {
        crossbeam_channel::select! {
            recv(rx) -> result => {
                return Opened::Stream(
                    result.unwrap_or_else(|_| Err("the open thread quit".into())),
                );
            }
            recv(cmd_rx) -> cmd => match cmd {
                Ok(AudioCmd::SetVolume(v)) => shared.set_volume(v),
                Ok(AudioCmd::Pause) => *autoplay = false,
                Ok(AudioCmd::Resume) => *autoplay = true,
                Ok(AudioCmd::Seek(ms)) => *start_ms = ms,
                Ok(cmd @ (AudioCmd::Stop | AudioCmd::Load { .. } | AudioCmd::Shutdown)) => {
                    return Opened::Abandoned(Some(cmd));
                }
                Err(_) => return Opened::Abandoned(None),
            },
        }
    }
}

pub fn spawn_decoder_thread(
    cmd_rx: Receiver<AudioCmd>,
    producer: Producer<f32>,
    shared: Arc<SharedPlayback>,
    events: EventSink,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("quickplay-audio-decoder".into())
        .spawn(move || {
            let mut producer = producer;
            decoder_loop(&cmd_rx, &mut producer, &shared, &events);
        })
}

fn set_state(shared: &SharedPlayback, events: &EventSink, state: PlayerState) {
    shared.set_state(state);
    events.emit(EngineEvent::State(state));
}

/// Flush and return to a clean idle: nothing queued, nothing paused, clock
/// at zero.
fn stop_playback(producer: &Producer<f32>, shared: &SharedPlayback, events: &EventSink) {
    // Silence first, then lift a pause so the callback actually drains.
    shared.drain_silent.store(true, Ordering::Release);
    shared.paused_output.store(false, Ordering::Release);
    drain_ring(producer, shared);
    shared.drain_silent.store(false, Ordering::Release);
    shared.paused_output.store(false, Ordering::Release);
    shared.restart_clock(0);
    set_state(shared, events, PlayerState::Idle);
}

/// What `play_track` hands back to the idle loop.
enum Exit {
    /// Track finished or was stopped; back to idle.
    Idle,
    /// A load arrived mid-track; process it before blocking again.
    Pending(AudioCmd),
    Shutdown,
}

fn decoder_loop(
    cmd_rx: &Receiver<AudioCmd>,
    producer: &mut Producer<f32>,
    shared: &Arc<SharedPlayback>,
    events: &EventSink,
) {
    let mut pending: Option<AudioCmd> = None;
    loop {
        let cmd = match pending.take() {
            Some(c) => c,
            None => match cmd_rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        match cmd {
            AudioCmd::Load {
                generation,
                path,
                mut start_ms,
                mut autoplay,
            } => {
                shared.set_state(PlayerState::Loading);
                // Flush whatever the previous track left in the ring. The
                // callback only pops when not paused, and must already be
                // silent when the pause lifts, or it would play a buffer of
                // the old track first.
                shared.drain_silent.store(true, Ordering::Release);
                shared.paused_output.store(false, Ordering::Release);
                drain_ring(producer, shared);
                let opened =
                    open_while_listening(cmd_rx, shared, &path, &mut autoplay, &mut start_ms);
                let mut stream = match opened {
                    Opened::Abandoned(next) => {
                        shared.drain_silent.store(false, Ordering::Release);
                        match next {
                            Some(AudioCmd::Stop) => stop_playback(producer, shared, events),
                            Some(load @ AudioCmd::Load { .. }) => pending = Some(load),
                            _ => return,
                        }
                        continue;
                    }
                    Opened::Stream(Ok(s)) => s,
                    Opened::Stream(Err(message)) => {
                        tracing::warn!(path = %path.display(), %message, "track failed to open");
                        shared.drain_silent.store(false, Ordering::Release);
                        set_state(shared, events, PlayerState::Idle);
                        events.emit(EngineEvent::Error {
                            generation: Some(generation),
                            message,
                        });
                        continue;
                    }
                };
                // A seek folded in during the open was measured against
                // nothing: bound it to this track as a session seek is.
                let start_ms = clamp_to_track(start_ms, stream.container_duration_ms);
                if start_ms > 0 {
                    // Nothing decoded yet, so the resampler is still the
                    // pass-through placeholder: no history to drop.
                    stream.seek_ms(start_ms);
                    stream.reset_decoder();
                }
                shared.restart_clock(start_ms);
                shared.paused_output.store(!autoplay, Ordering::Release);
                shared.drain_silent.store(false, Ordering::Release);
                events.emit(EngineEvent::Loaded {
                    generation,
                    duration_ms: stream.container_duration_ms,
                    codec: stream.codec.clone(),
                });
                set_state(
                    shared,
                    events,
                    if autoplay {
                        PlayerState::Playing
                    } else {
                        PlayerState::Paused
                    },
                );
                match play_track(cmd_rx, producer, shared, events, &mut stream, generation) {
                    Exit::Idle => {}
                    Exit::Pending(cmd) => pending = Some(cmd),
                    Exit::Shutdown => return,
                }
            }
            AudioCmd::SetVolume(v) => shared.set_volume(v),
            AudioCmd::Stop => stop_playback(producer, shared, events),
            AudioCmd::Shutdown => return,
            // Nothing is loaded: these have nothing to act on.
            AudioCmd::Pause | AudioCmd::Resume | AudioCmd::Seek(_) => {}
        }
    }
}

/// Everything a command needs while a track is open.
struct Session<'a> {
    producer: &'a mut Producer<f32>,
    shared: &'a SharedPlayback,
    events: &'a EventSink,
    stream: &'a mut ActiveStream,
    /// Decoded samples not yet pushed into the ring.
    out: Vec<f32>,
    /// The stream has ended; its tail is still playing out of the ring.
    eof: Option<Instant>,
    spectrum: SpectrumAnalyzer,
    bitrate: BitrateMeter,
}

impl Session<'_> {
    /// Hand the samples decoded since `before` to the analyser, timed to
    /// the output clock: everything pushed so far plus everything still
    /// waiting in `out` precedes them.
    fn feed_spectrum(&mut self, before: usize, rate: u32, channels: usize) {
        if self.out.len() <= before || !self.shared.spectrum_enabled.load(Ordering::Relaxed) {
            return;
        }
        let ahead = self.shared.samples_pushed.load(Ordering::Acquire) + self.out.len() as u64;
        let mut queue = self
            .shared
            .spectrum
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.spectrum
            .feed(&self.out[before..], channels, rate, ahead, &mut queue);
    }

    /// Queue a bitrate reading once the packets decoded since the last one
    /// hold a window of audio, due when the samples just decoded play:
    /// everything pushed so far plus everything waiting in `out`.
    fn read_bitrate(&mut self) {
        let Some(kbps) = self
            .bitrate
            .read(self.stream.packets_read, self.stream.src_sample_rate)
        else {
            return;
        };
        let due = self.shared.samples_pushed.load(Ordering::Acquire) + self.out.len() as u64;
        self.shared
            .bitrate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(due, kbps);
    }

    /// Move the stream to `ms` and start it afresh there: decoder state
    /// and the resampler, which `reset_decoder` empties too, so nothing
    /// from the old position plays first and the count that cuts the tail
    /// at the end of the track restarts from here.
    fn seek_to(&mut self, ms: u64) {
        self.stream.seek_ms(ms);
        self.stream.reset_decoder();
        self.bitrate.restart(self.stream.packets_read);
    }

    /// Apply one command. `Some(exit)` ends the track for the caller.
    fn handle(&mut self, cmd: AudioCmd) -> Option<Exit> {
        match cmd {
            AudioCmd::Pause => {
                self.shared.paused_output.store(true, Ordering::Release);
                set_state(self.shared, self.events, PlayerState::Paused);
                None
            }
            AudioCmd::Resume => {
                self.shared.paused_output.store(false, Ordering::Release);
                // The tail waits for the output, which does not play while
                // paused: its deadline counts from the resume.
                if let Some(since) = self.eof.as_mut() {
                    *since = Instant::now();
                }
                set_state(self.shared, self.events, PlayerState::Playing);
                None
            }
            AudioCmd::SetVolume(v) => {
                self.shared.set_volume(v);
                None
            }
            AudioCmd::Seek(ms) => {
                let ms = clamp_to_track(ms, self.stream.container_duration_ms);
                // The callback does not pop while paused, so lift the pause
                // for the flush and put it back after; silence first, so the
                // samples drained are never heard.
                let was_paused = self.shared.paused_output.load(Ordering::Acquire);
                self.shared.drain_silent.store(true, Ordering::Release);
                self.shared.paused_output.store(false, Ordering::Release);
                drain_ring(self.producer, self.shared);
                self.out.clear();
                self.spectrum.discard_pending();
                self.seek_to(ms);
                self.shared.restart_clock(ms);
                self.shared
                    .paused_output
                    .store(was_paused, Ordering::Release);
                self.shared.drain_silent.store(false, Ordering::Release);
                // Seeking back into a track that had reached its end.
                self.eof = None;
                None
            }
            AudioCmd::Stop => {
                stop_playback(self.producer, self.shared, self.events);
                Some(Exit::Idle)
            }
            load @ AudioCmd::Load { .. } => Some(Exit::Pending(load)),
            AudioCmd::Shutdown => Some(Exit::Shutdown),
        }
    }
}

/// Decode `stream` into the ring until it ends or a command interrupts.
fn play_track(
    cmd_rx: &Receiver<AudioCmd>,
    producer: &mut Producer<f32>,
    shared: &Arc<SharedPlayback>,
    events: &EventSink,
    stream: &mut ActiveStream,
    generation: u64,
) -> Exit {
    let dst_rate = shared.sample_rate();
    let dst_channels = shared.channels();
    let dst_layout = output_layout(dst_channels);
    let mut scratch: Vec<f32> = Vec::with_capacity(16_384);
    let mut logged_rate = false;
    let bitrate = BitrateMeter::new(stream.packets_read);
    let mut session = Session {
        producer,
        shared,
        events,
        stream,
        out: Vec::with_capacity(16_384),
        eof: None,
        spectrum: SpectrumAnalyzer::new(),
        bitrate,
    };

    loop {
        // 1. Every command that is already waiting.
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    if let Some(exit) = session.handle(cmd) {
                        return exit;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Exit::Shutdown,
            }
        }

        // 2. Paused: nothing to decode, block for the next command. Zero
        //    CPU while paused.
        if shared.paused_output.load(Ordering::Acquire) {
            if let Ok(cmd) = cmd_rx.recv_timeout(Duration::from_millis(250)) {
                if let Some(exit) = session.handle(cmd) {
                    return exit;
                }
            }
            continue;
        }

        // 3. Samples decoded earlier that did not fit: top the ring up, and
        //    when it is full come back to the command drain after a nap.
        if !session.out.is_empty() {
            let before = session.out.len();
            push_samples(session.producer, &mut session.out, dst_channels);
            let written = (before - session.out.len()) as u64;
            shared.samples_pushed.fetch_add(written, Ordering::AcqRel);
            if !session.out.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
        }

        // 4. Finished: let the ring play out before announcing the end, or
        //    the last second of the track would be cut.
        if let Some(since) = session.eof {
            if session.producer.slots() >= RING_CAPACITY || since.elapsed() > TAIL_TIMEOUT {
                set_state(shared, events, PlayerState::Ended);
                events.emit(EngineEvent::Ended { generation });
                return Exit::Idle;
            }
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }

        // 5. Decode the next packet. At the end of the stream the resampler's
        //    tail comes in `out` along with the `Ok(true)`, cut to the
        //    track's length; step 3 plays it before step 4 acts on the end.
        let before = session.out.len();
        match session
            .stream
            .decode_next(&mut session.out, &mut scratch, dst_rate, &dst_layout)
        {
            Ok(false) => {
                session.feed_spectrum(before, dst_rate, dst_channels);
                session.read_bitrate();
                if !logged_rate && session.stream.src_sample_rate > 0 {
                    logged_rate = true;
                    tracing::debug!(
                        src_rate = session.stream.src_sample_rate,
                        dst_rate,
                        dst_channels,
                        "decoding"
                    );
                }
            }
            Ok(true) => session.eof = Some(Instant::now()),
            Err(message) => {
                tracing::warn!(%message, "decode failed");
                stop_playback(session.producer, shared, events);
                events.emit(EngineEvent::Error {
                    generation: Some(generation),
                    message: message.into(),
                });
                return Exit::Idle;
            }
        }
    }
}

/// Push as many whole frames of `buf` into the ring as fit; what did not
/// fit stays at the front of `buf`. Whole frames only, as the callback
/// reads them: a ring holding half a frame would shift every later sample
/// one channel over.
fn push_samples(producer: &mut Producer<f32>, buf: &mut Vec<f32>, channels: usize) {
    let n = producer.slots().min(buf.len());
    let n = n - n % channels.max(1);
    if n == 0 {
        return;
    }
    if let Ok(chunk) = producer.write_chunk_uninit(n) {
        let written = chunk.fill_from_iter(buf.iter().copied());
        buf.drain(..written);
    }
}

/// Flush the ring through the callback (`drain_silent`), bounded. The caller
/// clears `drain_silent` once it has reset the clock.
fn drain_ring(producer: &Producer<f32>, shared: &SharedPlayback) {
    shared.drain_silent.store(true, Ordering::Release);
    let start = Instant::now();
    while producer.slots() < RING_CAPACITY && start.elapsed() < DRAIN_TIMEOUT {
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod tests {
    use super::{clamp_to_track, push_samples};

    #[test]
    fn a_position_stays_within_the_track() {
        assert_eq!(clamp_to_track(5_000, Some(3_000)), 2_999);
        assert_eq!(clamp_to_track(1_000, Some(3_000)), 1_000);
        assert_eq!(clamp_to_track(5_000, Some(0)), 5_000, "no length known");
        assert_eq!(clamp_to_track(5_000, None), 5_000);
    }

    #[test]
    fn only_whole_frames_go_into_the_ring() {
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(5);
        let mut buf = vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
        push_samples(&mut producer, &mut buf, 2);
        assert_eq!(
            buf,
            [4.0, 5.0, 6.0, 7.0],
            "two stereo frames fit in five slots"
        );
        assert_eq!(consumer.slots(), 4);
        consumer.pop().unwrap();
        push_samples(&mut producer, &mut buf, 2);
        assert_eq!(buf, [6.0, 7.0], "one frame more once two slots are free");
    }
}
