use flexi_logger::{writers::LogWriter, DeferredNow, FormatFunction};
use hbb_common::log::{self, Record};
use std::{
    io::{self, Write},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

const MAX_BUFFER: usize = 16 << 20;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct DropCounts {
    saturated: AtomicU64,
    oversized: AtomicU64,
    output_errors: AtomicU64,
}

pub(crate) struct BoundedWriter {
    send: Mutex<Option<SyncSender<Vec<u8>>>>,
    done: Mutex<Option<Receiver<()>>>,
    stats: Arc<DropCounts>,
    format: FormatFunction,
    max_line: usize,
}

struct CappedLine {
    bytes: Vec<u8>,
    limit: usize,
    too_long: bool,
}

impl Write for CappedLine {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.too_long = true;
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        let required = self.bytes.len() + data.len();
        if required > self.bytes.capacity() {
            let size = required.next_power_of_two().min(self.limit);
            self.bytes.reserve_exact(size - self.bytes.len());
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

impl BoundedWriter {
    fn new(
        mut sink: impl Write + Send + 'static,
        format: FormatFunction,
        records: usize,
        max_line: usize,
    ) -> io::Result<Self> {
        let (send, recv) = mpsc::sync_channel::<Vec<u8>>(records);
        let (finished, done) = mpsc::sync_channel(1);
        let stats = Arc::new(DropCounts::default());
        let worker_stats = Arc::clone(&stats);
        thread::Builder::new().name("bounded-diagnostics".into()).spawn(move || {
            let mut last = (0, 0, 0);
            for line in recv {
                if sink.write_all(&line).is_err() {
                    worker_stats.output_errors.fetch_add(1, Relaxed);
                    continue;
                }
                let totals = (
                    worker_stats.saturated.load(Relaxed),
                    worker_stats.oversized.load(Relaxed),
                    worker_stats.output_errors.load(Relaxed),
                );
                if totals != last {
                    if writeln!(sink, "[rustdesk diagnostics] dropped={} oversized={} output_errors={}", totals.0, totals.1, totals.2).is_err() {
                        worker_stats.output_errors.fetch_add(1, Relaxed);
                    }
                    last = totals;
                }
            }
            let _ = sink.flush();
            let _ = finished.send(());
        })?;
        Ok(Self { send: Mutex::new(Some(send)), done: Mutex::new(Some(done)), stats, format, max_line })
    }

    fn enqueue(&self, line: Vec<u8>) {
        let accepted = self.send.try_lock().ok()
            .and_then(|send| send.as_ref().map(|queue| queue.try_send(line).is_ok()))
            .unwrap_or(false);
        if !accepted {
            self.stats.saturated.fetch_add(1, Relaxed);
        }
    }

    fn stop(&self, timeout: Duration) {
        if let Ok(mut send) = self.send.lock() { send.take(); }
        // Bound shutdown even when a sink remains blocked; there is no join
        // from a request or logging callback into the sink thread.
        if let Ok(mut done) = self.done.lock() {
            if let Some(done) = done.take() { let _ = done.recv_timeout(timeout); }
        }
    }
}

impl LogWriter for BoundedWriter {
    fn write(&self, now: &mut DeferredNow, record: &Record<'_>) -> io::Result<()> {
        let mut line = CappedLine { bytes: Vec::with_capacity(self.max_line.min(1024)), limit: self.max_line, too_long: false };
        let fmt = (self.format)(&mut line, now, record);
        if fmt.is_err() || line.write_all(b"\n").is_err() {
            if line.too_long {
                self.stats.oversized.fetch_add(1, Relaxed);
            } else {
                self.stats.output_errors.fetch_add(1, Relaxed);
            }
            return Ok(());
        }
        self.enqueue(line.bytes);
        Ok(())
    }

    // Sink writes are unbuffered; shutdown supplies the drain.
    fn flush(&self) -> io::Result<()> { Ok(()) }
    fn shutdown(&self) { self.stop(SHUTDOWN_TIMEOUT); }
}

pub(crate) fn bounded_stdout(format: FormatFunction) -> io::Result<BoundedWriter> {
    fn setting(name: &str, default: usize, max: usize) -> usize {
        std::env::var(name).ok().and_then(|s| s.parse::<usize>().ok())
            .filter(|v| *v > 0 && *v <= max).unwrap_or(default)
    }
    let max_line = setting("RUSTDESK_DIAG_LINE_BYTES", 16 << 10, 64 << 10);
    let records = setting("RUSTDESK_DIAG_QUEUE_LINES", 256, 1024).min(MAX_BUFFER / max_line);
    BoundedWriter::new(io::stdout(), format, records, max_line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    struct Slow {
        ready: mpsc::Sender<()>,
        resume: Receiver<()>,
        first: bool,
    }
    impl Write for Slow {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !self.first {
                self.first = true;
                let _ = self.ready.send(());
                let _ = self.resume.recv();
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    #[test]
    fn slow_stdout_does_not_block_producers_or_unbounded_shutdown() {
        let (ready, waiting) = mpsc::channel();
        let (resume, parked) = mpsc::channel();
        let sink = Slow { ready, resume: parked, first: false };
        let logger = BoundedWriter::new(sink, flexi_logger::default_format, 1, 64).unwrap();
        logger.enqueue(b"first\n".to_vec());
        waiting.recv_timeout(Duration::from_secs(1)).unwrap();
        logger.enqueue(b"second\n".to_vec());
        for _ in 0..256 { logger.enqueue(b"dropped\n".to_vec()); }
        assert_eq!(logger.stats.saturated.load(Relaxed), 256);
        let clock = Instant::now();
        logger.stop(Duration::from_millis(15));
        assert!(clock.elapsed() < Duration::from_millis(500));
        resume.send(()).unwrap();
    }


    #[test]
    fn real_stdout_pipe_does_not_hang_logger_handle_shutdown() {
        use std::process::{self, Command, Stdio};
        const FLAG: &str = "RUSTDESK_SYNTHETIC_BLOCKED_SIGNAL_STDOUT";
        if std::env::var_os(FLAG).is_some() {
            let logger = flexi_logger::Logger::try_with_str("debug")
                .unwrap().log_to_writer(Box::new(bounded_stdout(flexi_logger::default_format).unwrap())).start().unwrap();
            let payload = "synthetic slow sink evidence only ".repeat(200);
            let before = Instant::now();
            for _ in 0..2048 { log::debug!("{}", payload); }
            assert!(before.elapsed() < Duration::from_secs(2));
            let before = Instant::now();
            drop(logger);
            assert!(before.elapsed() >= Duration::from_secs(1));
            assert!(before.elapsed() < Duration::from_secs(4));
            // The parent's pipe stays unread, so avoid harness success stdout.
            process::exit(0);
        }
        let start = Instant::now();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact").arg("diag_log::tests::real_stdout_pipe_does_not_hang_logger_handle_shutdown")
            .arg("--nocapture").env(FLAG, "1")
            .env("RUSTDESK_DIAG_LINE_BYTES", "8192").env("RUSTDESK_DIAG_QUEUE_LINES", "64")
            .stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                assert!(start.elapsed() >= Duration::from_secs(1), "stuck-sink child did not exercise bounded drain");
                break;
            }
            if start.elapsed() >= Duration::from_secs(8) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Rust diagnostic logger hung on unread stdout");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    #[test]
    fn oversized_format_never_enqueues_truncated_credential_or_line() {
        let logger = BoundedWriter::new(io::sink(), flexi_logger::default_format, 1, 32).unwrap();
        logger.write(
            &mut DeferredNow::new(),
            &Record::builder().args(format_args!("synthetic oversized line deliberately extends past a 32 byte safety envelope")).build(),
        ).unwrap();
        assert_eq!(logger.stats.oversized.load(Relaxed), 1);
        assert_eq!(logger.stats.saturated.load(Relaxed), 0);
        logger.stop(Duration::from_secs(1));
    }
}
