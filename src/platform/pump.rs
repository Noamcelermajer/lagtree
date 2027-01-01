//! Takes the command's output from the threads that read it to the one that shows it.
//!
//! Showing output takes as long as the user's terminal likes, and while text is selected
//! or Ctrl+S was pressed, that is forever. Nothing that is measured may wait for it. So the
//! readers only take the time and queue what they got, and a thread of its own runs the
//! [`OutputHandler`].

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::model::StreamKind;
use crate::stream::{OutputHandler, RecordedOutput};

/// How often the live status and the size of the terminal are updated.
pub const TICK: Duration = Duration::from_millis(50);
/// Memory for output that is not shown yet. When it is used up, the readers wait, and then
/// the command does, as it would for a slow terminal without lagtree.
const CAPACITY: usize = 4 * 1024 * 1024;
/// Output that arrives this close together gets the same time and is shown in one go.
const SAME_TIME_MS: f64 = 1.0;
/// Once the command has exited, its output counts as complete after this much silence.
const DRAIN_QUIET_MS: f64 = 250.0;
/// What the command left running may print for this long before it is cut off.
const DRAIN_MAX_MS: f64 = 3_000.0;
/// Pipes and terminals hold less than this, unless an administrator allows more.
const MAX_IN_FLIGHT: u64 = 1024 * 1024;

/// What the display thread needs from the platform.
pub trait Host: Send {
    /// What the command is waiting for, for the live status.
    fn waiting_on(&self) -> String;

    /// Size of the user's terminal as `(cols, rows)`.
    fn terminal_size(&self) -> Option<(u16, u16)>;

    /// The user's terminal has a new size, so the command's pseudo terminal needs one.
    fn resize(&self, cols: u16, rows: u16);

    /// Type the answer to a terminal query into the command's pseudo terminal.
    fn reply(&self, bytes: &[u8]);
}

/// The way of the output from the command to the user.
pub struct Pump {
    shared: Arc<Shared>,
    recording: Receiver<RecordedOutput>,
}

impl Pump {
    /// All times are measured from `start`.
    pub fn start(
        start: Instant,
        handler: Box<dyn OutputHandler>,
        host: impl Host + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            start,
            queue: Mutex::new(Queue::default()),
            filled: Condvar::new(),
            drained: Condvar::new(),
        });
        let (sender, recording) = mpsc::channel();
        let display = EndOnDrop(Arc::clone(&shared));
        std::thread::spawn(move || {
            let _ = sender.send(show(&display.0, handler, &host));
        });
        Self { shared, recording }
    }

    /// The place where the thread that reads `stream` delivers what it gets.
    pub fn inlet(&self, stream: StreamKind) -> Inlet {
        self.shared.queue().open_inlets += 1;
        Inlet { shared: Arc::clone(&self.shared), stream }
    }

    pub fn now_ms(&self) -> f64 {
        self.shared.now_ms()
    }

    /// All inlets were dropped, so nobody can write to the command's output any more.
    pub fn inlets_closed(&self) -> bool {
        self.shared.queue().open_inlets == 0
    }

    /// Nobody reads what lagtree writes for `stream` any more.
    pub fn reader_gone(&self, stream: StreamKind) -> bool {
        self.shared.queue().unwanted.contains(&stream)
    }

    /// After the command exited, wait for the output that is still on its way: until
    /// `done`, or until nothing more can be expected. Something the command left running
    /// may hold the output open for as long as it lives, so this is bounded.
    pub fn drain(&self, done: &mut dyn FnMut() -> bool) {
        let mut drain = Drain::new(self.now_ms(), &self.shared.queue());
        while !done() && !drain.is_over(self.now_ms(), &self.shared.queue()) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Show what is left and return the recording. Output that arrives later is thrown
    /// away. This takes as long as the user's terminal is paused, unless `give_up`.
    pub fn finish(self, give_up: &mut dyn FnMut() -> bool) -> io::Result<RecordedOutput> {
        self.shared.end();
        loop {
            match self.recording.recv_timeout(TICK) {
                Ok(recording) => return Ok(recording),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("the output could not be processed"));
                }
                Err(RecvTimeoutError::Timeout) if give_up() => {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "interrupted while the output could not be written, the measurement is lost",
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.shared.end();
    }
}

/// Belongs to the thread that reads one stream. Drop it at the end of the stream.
pub struct Inlet {
    shared: Arc<Shared>,
    stream: StreamKind,
}

impl Inlet {
    /// Deliver bytes that were read just now. Waits while too much is queued. Returns
    /// false if nobody wants more of this stream. Close it then, so that the command
    /// finds out.
    pub fn push(&self, bytes: &[u8]) -> bool {
        self.push_at(self.shared.now_ms(), bytes)
    }

    fn push_at(&self, at_ms: f64, bytes: &[u8]) -> bool {
        let mut queue = self.shared.queue();
        queue.held_up += 1;
        while queue.cost >= CAPACITY && !queue.refuses(self.stream) {
            queue = self.shared.drained.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
        queue.held_up -= 1;
        if !queue.refuses(self.stream) {
            queue.add(self.stream, at_ms, bytes);
            self.shared.filled.notify_one();
        }
        !queue.unwanted.contains(&self.stream)
    }
}

impl Drop for Inlet {
    fn drop(&mut self) {
        self.shared.queue().open_inlets -= 1;
    }
}

struct Chunk {
    stream: StreamKind,
    at_ms: f64,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Queue {
    chunks: VecDeque<Chunk>,
    /// Memory used by `chunks`.
    cost: usize,
    open_inlets: usize,
    /// Inlets that have output and wait for room.
    held_up: usize,
    /// Streams that nobody reads any more.
    unwanted: Vec<StreamKind>,
    /// The latest time the handler was or will be told.
    clock_ms: f64,
    last_output_ms: f64,
    received: u64,
    ended_ms: Option<f64>,
}

impl Queue {
    fn refuses(&self, stream: StreamKind) -> bool {
        self.ended_ms.is_some() || self.unwanted.contains(&stream)
    }

    /// Time never goes backwards for the handler, although two readers can overtake each
    /// other between taking the time and delivering.
    fn advance(&mut self, now_ms: f64) -> f64 {
        self.clock_ms = self.clock_ms.max(now_ms);
        self.clock_ms
    }

    fn add(&mut self, stream: StreamKind, at_ms: f64, bytes: &[u8]) {
        let at_ms = self.advance(at_ms);
        self.last_output_ms = at_ms;
        self.received += bytes.len() as u64;
        self.cost += bytes.len();
        match self.chunks.back_mut() {
            Some(last) if last.stream == stream && at_ms - last.at_ms < SAME_TIME_MS => {
                last.bytes.extend_from_slice(bytes);
            }
            _ => {
                self.cost += size_of::<Chunk>();
                self.chunks.push_back(Chunk { stream, at_ms, bytes: bytes.to_vec() });
            }
        }
    }

    fn take(&mut self) -> Option<Chunk> {
        let chunk = self.chunks.pop_front()?;
        self.cost -= size_of::<Chunk>() + chunk.bytes.len();
        Some(chunk)
    }
}

struct Shared {
    start: Instant,
    queue: Mutex<Queue>,
    /// Something was queued, or the output has ended.
    filled: Condvar,
    /// Something was taken out, or it is not wanted any more.
    drained: Condvar,
}

enum Event {
    Output(Chunk),
    Tick(f64),
    End(f64),
}

impl Shared {
    fn now_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next thing to show. There is only a tick if nothing is waiting.
    fn next(&self, tick_at: Instant) -> Event {
        let mut queue = self.queue();
        loop {
            if let Some(chunk) = queue.take() {
                self.drained.notify_all();
                return Event::Output(chunk);
            }
            if let Some(ended_ms) = queue.ended_ms {
                return Event::End(ended_ms);
            }
            let left = tick_at.saturating_duration_since(Instant::now());
            if left.is_zero() && queue.held_up == 0 {
                return Event::Tick(queue.advance(self.now_ms()));
            }
            let wait = left.max(Duration::from_millis(1));
            queue = self.filled.wait_timeout(queue, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Nothing is queued except what may have arrived just now.
    fn caught_up(&self) -> bool {
        self.queue().chunks.len() <= 1
    }

    fn close(&self, stream: StreamKind) {
        let mut queue = self.queue();
        if !queue.unwanted.contains(&stream) {
            queue.unwanted.push(stream);
            self.drained.notify_all();
        }
    }

    /// Accept no more output.
    fn end(&self) {
        let mut queue = self.queue();
        if queue.ended_ms.is_none() {
            queue.ended_ms = Some(queue.advance(self.now_ms()));
            self.filled.notify_all();
            self.drained.notify_all();
        }
    }
}

/// Even if the display thread panics, the readers must not wait for it.
struct EndOnDrop(Arc<Shared>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Runs on the display thread. Everything here may block for as long as it takes.
fn show(shared: &Shared, mut handler: Box<dyn OutputHandler>, host: &dyn Host) -> RecordedOutput {
    let mut size = host.terminal_size();
    let mut tick_at = Instant::now() + TICK;
    let mut shown_ms = f64::NEG_INFINITY;
    let ended_ms = loop {
        match shared.next(tick_at) {
            Event::Output(chunk) => {
                handler.on_bytes(chunk.stream, chunk.at_ms, &chunk.bytes);
                let replies = handler.take_replies();
                if !replies.is_empty() {
                    host.reply(&replies);
                }
                let is_flood = chunk.at_ms - shown_ms < 2.0 * SAME_TIME_MS;
                shown_ms = chunk.at_ms;
                if is_flood && shared.caught_up() {
                    // Let some output pile up. Otherwise a program that prints many lines
                    // would wake this thread, and cause a write, for each of them.
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Event::Tick(now_ms) => handler.on_tick(now_ms, &|| host.waiting_on()),
            Event::End(ended_ms) => break ended_ms,
        }
        for stream in [StreamKind::Stdout, StreamKind::Stderr, StreamKind::Pty] {
            if handler.reader_gone(stream) {
                shared.close(stream);
            }
        }
        if Instant::now() >= tick_at {
            if let Some((cols, rows)) = host.terminal_size().filter(|now| Some(*now) != size) {
                size = Some((cols, rows));
                handler.resize(cols, rows);
                host.resize(cols, rows);
            }
            tick_at = Instant::now() + TICK;
        }
    };
    handler.finish(ended_ms);
    handler.take_output()
}

/// Decides when to stop waiting for output after the command exited.
struct Drain {
    /// Start of the current silence.
    quiet_since_ms: f64,
    checked_ms: f64,
    waited_ms: f64,
    received_before: u64,
}

impl Drain {
    fn new(now_ms: f64, queue: &Queue) -> Self {
        Self {
            quiet_since_ms: now_ms,
            checked_ms: now_ms,
            waited_ms: 0.0,
            received_before: queue.received,
        }
    }

    fn is_over(&mut self, now_ms: f64, queue: &Queue) -> bool {
        let passed_ms = now_ms - std::mem::replace(&mut self.checked_ms, now_ms);
        if queue.held_up > 0 {
            // The terminal is slow. That says nothing about how much is still coming, but
            // what the command itself wrote cannot be more than this.
            self.quiet_since_ms = now_ms;
            return queue.received - self.received_before > MAX_IN_FLIGHT;
        }
        self.waited_ms += passed_ms;
        self.quiet_since_ms = self.quiet_since_ms.max(queue.last_output_ms);
        now_ms - self.quiet_since_ms > DRAIN_QUIET_MS || self.waited_ms > DRAIN_MAX_MS
    }
}

#[cfg(test)]
mod tests;
