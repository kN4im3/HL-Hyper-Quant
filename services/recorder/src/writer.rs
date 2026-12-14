//! Per-table batching writer with retry, bounded memory and deduplicated retries.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use crate::clickhouse::ClickHouse;
use crate::config::ClickHouseConfig;

/// Counters per table, read by the periodic stats log.
#[derive(Debug, Default)]
pub struct TableStats {
    pub received: AtomicU64,
    pub written: AtomicU64,
    pub dropped: AtomicU64,
    pub insert_errors: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct WriterSettings {
    pub batch_rows: usize,
    pub flush_interval: Duration,
    pub max_buffer_rows: usize,
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    /// Attempts for the final flush on shutdown.
    pub final_attempts: u32,
}

impl WriterSettings {
    pub fn from_config(cfg: &ClickHouseConfig) -> Self {
        Self {
            batch_rows: cfg.batch_rows,
            flush_interval: Duration::from_millis(cfg.flush_interval_ms),
            max_buffer_rows: cfg.max_buffer_rows,
            min_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            final_attempts: 5,
        }
    }
}

/// Sending side of one table's writer. Dropping every handle flushes and stops the writer.
#[derive(Debug, Clone)]
pub struct TableSender {
    tx: mpsc::Sender<String>,
    stats: Arc<TableStats>,
}

impl TableSender {
    /// Queue a JSONEachRow line. Waits if the writer is behind (back-pressure).
    pub async fn send(&self, line: String) {
        self.stats.received.fetch_add(1, Ordering::Relaxed);
        if self.tx.send(line).await.is_err() {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub fn spawn_writer(
    ch: ClickHouse,
    table: &'static str,
    settings: WriterSettings,
) -> (TableSender, Arc<TableStats>, JoinHandle<()>) {
    let stats = Arc::new(TableStats::default());
    // The channel is a short hand-off queue; the real buffer is `Writer::buf`.
    let (tx, rx) = mpsc::channel(settings.batch_rows.max(1024));
    let writer = Writer { ch, table, settings, rx, buf: VecDeque::new(), in_flight: None, stats: stats.clone() };
    let handle = tokio::spawn(writer.run());
    (TableSender { tx, stats: stats.clone() }, stats, handle)
}

struct Writer {
    ch: ClickHouse,
    table: &'static str,
    settings: WriterSettings,
    rx: mpsc::Receiver<String>,
    buf: VecDeque<String>,
    /// A batch that failed to insert. It is retried as-is, with the same deduplication token.
    in_flight: Option<(String, Vec<String>)>,
    stats: Arc<TableStats>,
}

impl Writer {
    async fn run(mut self) {
        let mut tick = tokio::time::interval(self.settings.flush_interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut backoff = self.settings.min_backoff;
        let mut next_try = Instant::now();
        let mut last_flush = Instant::now();

        loop {
            let closed = tokio::select! {
                r = self.rx.recv() => match r {
                    Some(line) => { self.push(line); false }
                    None => true,
                },
                _ = tick.tick() => false,
            };
            while let Ok(line) = self.rx.try_recv() {
                self.push(line);
            }
            if closed {
                self.final_flush().await;
                return;
            }

            let due = self.in_flight.is_some()
                || self.buf.len() >= self.settings.batch_rows
                || (!self.buf.is_empty() && last_flush.elapsed() >= self.settings.flush_interval);
            if !due || Instant::now() < next_try {
                continue;
            }
            // Keep inserting while full batches are waiting.
            loop {
                match self.flush_once().await {
                    Ok(()) => {
                        backoff = self.settings.min_backoff;
                        last_flush = Instant::now();
                        if self.buf.len() < self.settings.batch_rows {
                            break;
                        }
                    }
                    Err(e) => {
                        self.stats.insert_errors.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(table = self.table, buffered = self.buf.len(), retry_in = ?backoff, error = %e, "insert failed");
                        next_try = Instant::now() + backoff;
                        backoff = (backoff * 2).min(self.settings.max_backoff);
                        break;
                    }
                }
            }
        }
    }

    fn push(&mut self, line: String) {
        self.buf.push_back(line);
        if self.buf.len() > self.settings.max_buffer_rows {
            self.buf.pop_front();
            let dropped = self.stats.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                tracing::error!(table = self.table, dropped, "buffer full, dropping oldest rows");
            }
        }
    }

    async fn flush_once(&mut self) -> anyhow::Result<()> {
        if self.in_flight.is_none() {
            if self.buf.is_empty() {
                return Ok(());
            }
            let n = self.buf.len().min(self.settings.batch_rows);
            let rows: Vec<String> = self.buf.drain(..n).collect();
            let token = format!("{}-{:032x}", self.table, rand::random::<u128>());
            self.in_flight = Some((token, rows));
        }
        if let Some((token, rows)) = &self.in_flight {
            self.ch.insert_json(self.table, rows, token).await?;
            self.stats.written.fetch_add(rows.len() as u64, Ordering::Relaxed);
        }
        self.in_flight = None;
        Ok(())
    }

    async fn final_flush(&mut self) {
        let mut attempts = 0;
        while self.in_flight.is_some() || !self.buf.is_empty() {
            match self.flush_once().await {
                Ok(()) => attempts = 0,
                Err(e) => {
                    attempts += 1;
                    self.stats.insert_errors.fetch_add(1, Ordering::Relaxed);
                    if attempts >= self.settings.final_attempts {
                        let lost = self.buf.len() + self.in_flight.as_ref().map_or(0, |(_, r)| r.len());
                        self.stats.dropped.fetch_add(lost as u64, Ordering::Relaxed);
                        tracing::error!(table = self.table, lost, error = %e, "giving up on final flush");
                        return;
                    }
                    tokio::time::sleep(self.settings.min_backoff * attempts).await;
                }
            }
        }
    }
}
