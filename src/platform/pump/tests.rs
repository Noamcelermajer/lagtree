use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use super::*;

type Log = Arc<Mutex<Vec<String>>>;

/// Writes down what it is told, and behaves like a terminal that can be paused.
struct FakeHandler {
    log: Log,
    /// Each output waits for a message, or for the other side to be dropped.
    paused: Option<Receiver<()>>,
    gone: Option<StreamKind>,
}

impl OutputHandler for FakeHandler {
    fn on_bytes(&mut self, stream: StreamKind, now_ms: f64, chunk: &[u8]) {
        if let Some(paused) = &self.paused {
            let _ = paused.recv();
        }
        assert_ne!(chunk, b"panic");
        let text = String::from_utf8_lossy(chunk);
        self.log.lock().unwrap().push(format!("{stream:?} {now_ms} {text}"));
    }

    fn on_tick(&mut self, _now_ms: f64, active: &dyn Fn() -> String) {
        self.log.lock().unwrap().push(format!("tick {}", active()));
    }

    fn finish(&mut self, _now_ms: f64) {
        self.log.lock().unwrap().push("finish".to_string());
    }

    fn take_replies(&mut self) -> Vec<u8> {
        b"reply".to_vec()
    }

    fn reader_gone(&self, stream: StreamKind) -> bool {
        self.gone == Some(stream)
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.log.lock().unwrap().push(format!("resize {cols}x{rows}"));
    }

    fn take_output(&mut self) -> RecordedOutput {
        RecordedOutput { dropped_lines: 7, ..Default::default() }
    }
}

struct FakeHost {
    log: Log,
    /// Sizes reported one after the other.
    sizes: Mutex<Vec<(u16, u16)>>,
}

impl Host for FakeHost {
    fn waiting_on(&self) -> String {
        "rustc".to_string()
    }

    fn terminal_size(&self) -> Option<(u16, u16)> {
        let mut sizes = self.sizes.lock().unwrap();
        Some(if sizes.len() > 1 { sizes.remove(0) } else { sizes[0] })
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.log.lock().unwrap().push(format!("host {cols}x{rows}"));
    }

    fn reply(&self, bytes: &[u8]) {
        self.log.lock().unwrap().push(String::from_utf8_lossy(bytes).into_owned());
    }
}

fn start(paused: Option<Receiver<()>>, gone: Option<StreamKind>) -> (Pump, Log) {
    let log = Log::default();
    let handler = Box::new(FakeHandler { log: Arc::clone(&log), paused, gone });
    let host =
        FakeHost { log: Arc::clone(&log), sizes: Mutex::new(vec![(80, 24), (80, 24), (90, 30)]) };
    (Pump::start(Instant::now(), handler, host), log)
}

/// A pump whose terminal is paused until the sender is dropped.
fn start_paused() -> (Pump, Log, Sender<()>) {
    let (resume, paused) = mpsc::channel();
    let (pump, log) = start(Some(paused), None);
    (pump, log, resume)
}

fn never() -> bool {
    false
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let begun = Instant::now();
    while !condition() {
        assert!(begun.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Output for the log without the events that depend on the clock.
fn output(log: &Log) -> Vec<String> {
    let log = log.lock().unwrap();
    log.iter().filter(|l| l.starts_with("Std") || l.starts_with("Pty")).cloned().collect()
}

/// A thread that delivers more than fits while the terminal is paused.
fn flood(pump: &Pump, stream: StreamKind) -> JoinHandle<bool> {
    let inlet = pump.inlet(stream);
    let reader = std::thread::spawn(move || {
        let block = vec![b'x'; CAPACITY / 4];
        // One is taken out by the display, four fill the queue, the sixth has to wait.
        (0..6).all(|i| inlet.push_at(f64::from(i) * 10.0, &block))
    });
    wait_until("the reader was not held up", || pump.shared.queue().held_up > 0);
    reader
}

#[test]
fn a_paused_terminal_does_not_delay_time_stamps() {
    let (pump, log, resume) = start_paused();
    let inlet = pump.inlet(StreamKind::Stdout);
    for second in 1..=5 {
        // Blocks forever if reading has to wait for the terminal.
        assert!(inlet.push_at(f64::from(second) * 1e6, b"tick"));
    }
    assert!(output(&log).is_empty());
    drop(resume);
    assert_eq!(pump.finish(&mut never).unwrap().dropped_lines, 7);
    let want: Vec<String> = (1..=5).map(|s| format!("Stdout {s}000000 tick")).collect();
    assert_eq!(output(&log), want);
    assert_eq!(log.lock().unwrap().last().unwrap(), "finish");
}

#[test]
fn a_full_queue_holds_the_reader_until_there_is_room() {
    let (pump, log, resume) = start_paused();
    let reader = flood(&pump, StreamKind::Stdout);
    assert!(pump.shared.queue().cost < CAPACITY * 2);
    drop(resume);
    assert!(reader.join().unwrap());
    pump.finish(&mut never).unwrap();
    assert_eq!(output(&log).len(), 6, "something was lost");
}

#[test]
fn nobody_waits_for_a_terminal_that_stays_paused() {
    let (pump, _log, _paused) = start_paused();
    let reader = flood(&pump, StreamKind::Stdout);
    let late = pump.inlet(StreamKind::Stderr);
    let shared = Arc::clone(&pump.shared);
    let error = pump.finish(&mut || true).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    // The reader goes on, so that what was left running does not block.
    assert!(reader.join().unwrap());
    let before = shared.queue().received;
    assert!(late.push(b"late"));
    assert_eq!(shared.queue().received, before);
}

#[test]
fn a_stream_without_a_reader_is_closed() {
    let (pump, log) = start(None, Some(StreamKind::Stdout));
    let (out, err) = (pump.inlet(StreamKind::Stdout), pump.inlet(StreamKind::Stderr));
    out.push_at(1.0, b"x");
    wait_until("nobody noticed", || pump.reader_gone(StreamKind::Stdout));
    assert!(!out.push_at(2.0, b"y"));
    assert!(!pump.reader_gone(StreamKind::Stderr) && err.push_at(3.0, b"z"));
    assert!(!pump.inlets_closed());
    drop((out, err));
    assert!(pump.inlets_closed());
    pump.finish(&mut never).unwrap();
    assert_eq!(output(&log), ["Stdout 1 x", "Stderr 3 z"]);
}

#[test]
fn a_reader_that_waits_for_room_notices_that_nobody_reads() {
    let (pump, _log, _paused) = start_paused();
    let reader = flood(&pump, StreamKind::Pty);
    pump.shared.close(StreamKind::Pty);
    assert!(!reader.join().unwrap());
}

#[test]
fn a_panic_while_showing_output_does_not_block_the_command() {
    let (pump, _log) = start(None, None);
    let inlet = pump.inlet(StreamKind::Stdout);
    inlet.push_at(1.0, b"panic");
    wait_until("still accepts output", || pump.shared.queue().ended_ms.is_some());
    assert!(inlet.push_at(2.0, &vec![0; CAPACITY * 2]) && inlet.push_at(3.0, b"x"));
    assert!(pump.finish(&mut never).is_err());
}

#[test]
fn silence_is_used_for_the_status_and_new_sizes() {
    let (pump, log) = start(None, None);
    pump.inlet(StreamKind::Pty).push_at(1.0, b"x");
    wait_until("no resize", || log.lock().unwrap().iter().any(|l| l == "host 90x30"));
    pump.finish(&mut never).unwrap();
    let log = log.lock().unwrap();
    assert_eq!(log[..3], ["Pty 1 x", "reply", "tick rustc"]);
    assert_eq!(log.iter().filter(|l| l.contains("90x30")).count(), 2);
}

#[test]
fn output_of_the_same_moment_is_joined() {
    let mut queue = Queue::default();
    for (at_ms, stream, text) in [
        (1.0, StreamKind::Stdout, "a"),
        (1.5, StreamKind::Stdout, "b"),
        (1.9, StreamKind::Stdout, "c"),
        (2.0, StreamKind::Stdout, "d"),
        (2.1, StreamKind::Stderr, "e"),
        // Overtaken by the other reader.
        (2.05, StreamKind::Stdout, "f"),
    ] {
        queue.add(stream, at_ms, text.as_bytes());
    }
    let chunks: Vec<_> = std::iter::from_fn(|| queue.take())
        .map(|c| (c.at_ms, String::from_utf8(c.bytes).unwrap()))
        .collect();
    let want = [(1.0, "abc"), (2.0, "d"), (2.1, "e"), (2.1, "f")];
    assert_eq!(chunks, want.map(|(at, text)| (at, text.to_string())));
    assert_eq!(queue.cost, 0);
}

/// Checks every 10 ms, returns when waiting ended.
fn drained_at(queue: &mut Queue, mut change: impl FnMut(f64, &mut Queue)) -> Option<f64> {
    let mut drain = Drain::new(1_000.0, queue);
    (1..2_000).map(|i| 1_000.0 + f64::from(i) * 10.0).find(|&now| {
        change(now, queue);
        drain.is_over(now, queue)
    })
}

#[test]
fn draining_ends_after_silence() {
    // The last output was long before the exit.
    let mut queue = Queue { last_output_ms: 100.0, ..Queue::default() };
    assert_eq!(drained_at(&mut queue, |_, _| {}), Some(1_260.0));
    let until_1500 = |now: f64, queue: &mut Queue| queue.last_output_ms = now.min(1_500.0);
    assert_eq!(drained_at(&mut Queue::default(), until_1500), Some(1_760.0));
}

#[test]
fn draining_ends_although_something_keeps_printing() {
    let printing = |now: f64, queue: &mut Queue| queue.last_output_ms = now;
    assert_eq!(drained_at(&mut Queue::default(), printing), Some(4_010.0));
}

#[test]
fn draining_waits_for_a_slow_terminal() {
    let paused = |now: f64, queue: &mut Queue| queue.held_up = usize::from(now < 9_000.0);
    assert_eq!(drained_at(&mut Queue::default(), paused), Some(9_250.0));
    // But not for more than the command can have left behind.
    let endless = |_: f64, queue: &mut Queue| {
        queue.held_up = 1;
        queue.received += 64 * 1024;
    };
    assert_eq!(drained_at(&mut Queue::default(), endless), Some(1_170.0));
}
