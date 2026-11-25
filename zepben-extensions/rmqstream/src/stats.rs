//! Statistics for the performance of the results stream.
//!
//! Uses of atomics in this module are very conservative. [Ordering::SeqCst] is used here as a safe
//! option, to avoid having to check all atomic uses for ordering constraints. It would be possible
//! to use a more relaxed memory ordering.

use crate::monitoring::{flush_metrics, initialise_metrics};

use opentelemetry::{
    KeyValue, global,
    metrics::{Counter, Meter},
};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::sync::watch::Sender;
use tracing::info;

/// Statistics for the performance and health of the results stream.
pub struct Stats {
    /// The metrics provider. This is retained so we can flush all metrics when exiting. This is
    /// `None` if metrics are not enabled.
    pub metrics_provider: Option<SdkMeterProvider>,

    busy_time: Mutex<Duration>,
    start_time: Instant,

    /// The number of bytes that have been asked to be sent by unique messages.
    pub bytes_sent: ExposedCounter,
    /// The number of messages unique messages that we have asked to be sent. These may not have all
    /// made it to RabbitMQ, or been confirmed.
    pub messages_sent: ExposedCounter,
    /// The number of messages that fail to send after retries
    pub messages_failed: ExposedCounter,
    pub messages_confirmed: ExposedCounter,
    /// Explicitly unconfirmed messages
    pub messages_unconfirmed: ExposedCounter,
    pub messages_retried: ExposedCounter,

    /// The number of times that we have timed out waiting for no inflight messages
    pub no_inflight_timeouts: ExposedCounter,
    /// The number of times that disconnecting from RabbitMQ has failed
    pub disconnects_failed: ExposedCounter,

    /// The number of inflight messages
    inflight_messages: Sender<u64>,
}

impl Stats {
    pub fn new(sender: Sender<u64>) -> Self {
        let metrics_provider = initialise_metrics();

        Self {
            metrics_provider,
            busy_time: Mutex::const_new(Duration::ZERO),
            start_time: Instant::now(),
            bytes_sent: ExposedCounter::new("bytes_sent"),
            messages_sent: ExposedCounter::new("messages_sent"),
            messages_failed: ExposedCounter::new("messages_failed"),
            messages_confirmed: ExposedCounter::new("messages_confirmed"),
            messages_unconfirmed: ExposedCounter::new("messages_unconfirmed"),
            messages_retried: ExposedCounter::new("messages_retried"),
            no_inflight_timeouts: ExposedCounter::new("no_inflight_timeouts"),
            disconnects_failed: ExposedCounter::new("disconnects_failed"),
            inflight_messages: sender,
        }
    }

    pub fn increment_messages_sent(&self) {
        self.messages_sent.add(1);
        self.inflight_messages.send_modify(|x| *x += 1);
    }

    pub fn increment_messages_confirmed(&self) {
        self.messages_confirmed.add(1);
        self.inflight_messages.send_modify(|x| *x -= 1);
    }

    pub fn increment_messages_unconfirmed(&self) {
        self.messages_unconfirmed.add(1);
        self.inflight_messages.send_modify(|x| *x -= 1);
    }

    pub fn increment_messages_failed(&self) {
        self.messages_failed.add(1);
        self.inflight_messages.send_modify(|x| *x -= 1);
    }

    pub async fn add_busy(&self, busy: Duration) {
        *self.busy_time.lock().await += busy
    }

    pub async fn log_summary(&self) {
        let total_messages = self.messages_sent.get();
        let seconds_elapsed = self.start_time.elapsed().as_secs_f64();
        let busy_percent = (self.busy_time.lock().await.as_secs_f64() / seconds_elapsed) * 100.0;
        let msg_per_sec = self.messages_sent.get() as f64 / seconds_elapsed;
        let bits_per_sec = 8.0 * self.bytes_sent.get() as f64 / seconds_elapsed;

        info!(
            "results stream statistics: {total_messages} total messages, {busy_percent:.2}% busy, {msg_per_sec:.2} msg/sec, {bits_per_sec:.2} bits/sec",
        );
    }

    /// Flush the metrics tracking these statistics.
    pub fn flush(&self) {
        if let Some(ref metrics_provider) = self.metrics_provider {
            flush_metrics(metrics_provider);
        }
    }
}

/// The name of the meter for all results stream metrics.
const METER_NAME: &str = "results_stream";

/// How long a gRPC results stream has been open, and how long sending has been blocked waiting for
/// the result processor. These are exposed as observable counters, which are read from atomics and
/// a small mutex of their own, so collecting them never waits on the stream. Neither value ever
/// decreases.
#[derive(Clone)]
pub struct StreamTimes(Arc<StreamTimesInner>);

struct StreamTimesInner {
    opened: Instant,
    /// The time the stream has been open, in nanoseconds. This stops increasing once the stream is
    /// finished.
    open_nanos: AtomicU64,
    finished: AtomicBool,
    /// The blocked time. The completed waits and the current wait are kept together under a lock, so
    /// a wait ending while it is being read can't be counted twice.
    blocked: std::sync::Mutex<Blocked>,
    /// Pauses a read of the blocked time once, while holding the lock, to test reads racing waits.
    #[cfg(test)]
    read_pause: std::sync::Mutex<Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>>,
}

#[derive(Default)]
struct Blocked {
    /// The total time of completed waits for space in the send channel, in nanoseconds.
    completed: u64,
    /// When the current wait started, in nanoseconds since `opened`.
    since: Option<u64>,
    /// The largest blocked time reported, in nanoseconds.
    reported: u64,
}

impl StreamTimes {
    /// Start timing a stream which has just been opened.
    pub fn start() -> Self {
        StreamTimes(Arc::new(StreamTimesInner {
            opened: Instant::now(),
            open_nanos: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            blocked: std::sync::Mutex::default(),
            #[cfg(test)]
            read_pause: std::sync::Mutex::new(None),
        }))
    }

    /// Register the `results_stream_blocked_seconds` and `results_stream_open_seconds` observable
    /// counters with the given meter.
    pub fn register(&self, meter: &Meter) {
        let attributes = [KeyValue::new("stream", "rust")];

        let times = self.clone();
        let blocked_attributes = attributes.clone();
        meter
            .f64_observable_counter("results_stream_blocked_seconds")
            .with_unit("s")
            .with_description("Time the results stream has spent blocked by flow control")
            .with_callback(move |observer| {
                observer.observe(times.blocked_seconds(), &blocked_attributes)
            })
            .build();

        let times = self.clone();
        meter
            .f64_observable_counter("results_stream_open_seconds")
            .with_unit("s")
            .with_description("Time the results stream has been open")
            .with_callback(move |observer| observer.observe(times.open_seconds(), &attributes))
            .build();
    }

    /// Register the observable counters with the `results_stream` meter of the global provider.
    pub fn register_global(&self) {
        self.register(&global::meter(METER_NAME));
    }

    /// Start waiting for space in the send channel. A wait in progress is included in the blocked
    /// time, so a long stall shows up while it is happening.
    pub fn start_blocked(&self) {
        let mut blocked = self.blocked();
        blocked.since = Some(self.since_opened());
    }

    /// Stop waiting for space in the send channel.
    pub fn end_blocked(&self) {
        let mut blocked = self.blocked();
        if let Some(since) = blocked.since.take() {
            blocked.completed += self.since_opened().saturating_sub(since);
        }
    }

    /// Stop the open time increasing. Later calls have no effect.
    pub fn finish(&self) {
        if !self.0.finished.swap(true, SeqCst) {
            self.update_open();
        }
    }

    pub fn blocked_seconds(&self) -> f64 {
        let mut blocked = self.blocked();
        let current = match blocked.since {
            Some(since) => self.since_opened().saturating_sub(since),
            None => 0,
        };

        #[cfg(test)]
        if let Some((paused, resume)) = self.0.read_pause.lock().unwrap().take() {
            paused.wait();
            resume.wait();
        }

        let total = blocked.completed.saturating_add(current);
        blocked.reported = blocked.reported.max(total);
        Duration::from_nanos(blocked.reported).as_secs_f64()
    }

    pub fn open_seconds(&self) -> f64 {
        if !self.0.finished.load(SeqCst) {
            self.update_open();
        }
        Duration::from_nanos(self.0.open_nanos.load(SeqCst)).as_secs_f64()
    }

    /// Update the open time. `fetch_max` means the open time never decreases, even if this races
    /// with finishing.
    fn update_open(&self) {
        self.0.open_nanos.fetch_max(self.since_opened(), SeqCst);
    }

    /// Lock the blocked time. A poisoned lock is still used, as the values are always consistent.
    fn blocked(&self) -> std::sync::MutexGuard<'_, Blocked> {
        self.0.blocked.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn since_opened(&self) -> u64 {
        nanos(self.0.opened.elapsed())
    }
}

fn nanos(duration: Duration) -> u64 {
    duration.as_nanos().try_into().unwrap_or(u64::MAX)
}

/// An atomic counter that is also exposed as a metric.
#[derive(Debug)]
pub struct ExposedCounter {
    count: AtomicU64,
    counter: Counter<u64>,
}

impl ExposedCounter {
    pub fn new(metric_name: &'static str) -> Self {
        let meter = global::meter(METER_NAME);
        let counter = meter.u64_counter(metric_name).build();

        Self {
            count: AtomicU64::new(0),
            counter,
        }
    }

    pub fn add(&self, x: u64) {
        self.count.fetch_add(x, SeqCst);
        self.counter.add(x, &[]);
    }

    pub fn get(&self) -> u64 {
        self.count.load(SeqCst)
    }
}

impl PartialEq<u64> for ExposedCounter {
    fn eq(&self, other: &u64) -> bool {
        self.count.load(SeqCst) == *other
    }
}

impl PartialEq for ExposedCounter {
    fn eq(&self, other: &Self) -> bool {
        self.count.load(SeqCst) == other.count.load(SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::{
        InMemoryMetricExporter,
        data::{AggregatedMetrics, MetricData},
    };

    /// Collect the stream times through a meter provider, returning (name, unit, value, attributes)
    /// for each counter.
    fn collect(
        provider: &SdkMeterProvider,
        exporter: &InMemoryMetricExporter,
    ) -> Vec<(String, String, f64, Vec<KeyValue>)> {
        exporter.reset();
        provider.force_flush().unwrap();

        let mut collected = Vec::new();
        for resource_metrics in exporter.get_finished_metrics().unwrap() {
            for scope_metrics in resource_metrics.scope_metrics() {
                assert_eq!(METER_NAME, scope_metrics.scope().name());
                for metric in scope_metrics.metrics() {
                    let AggregatedMetrics::F64(MetricData::Sum(sum)) = metric.data() else {
                        panic!("{} is not an f64 sum", metric.name())
                    };
                    assert!(sum.is_monotonic());
                    for point in sum.data_points() {
                        collected.push((
                            metric.name().to_string(),
                            metric.unit().to_string(),
                            point.value(),
                            point.attributes().cloned().collect(),
                        ));
                    }
                }
            }
        }
        collected.sort_by(|a, b| a.0.cmp(&b.0));
        collected
    }

    #[test]
    fn stream_times_are_exported_as_observable_counters() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();

        let times = StreamTimes::start();
        times.register(&provider.meter(METER_NAME));
        times.start_blocked();
        std::thread::sleep(Duration::from_millis(20));
        times.end_blocked();
        times.finish();

        let collected = collect(&provider, &exporter);
        let names: Vec<_> = collected.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(
            vec![
                "results_stream_blocked_seconds",
                "results_stream_open_seconds"
            ],
            names
        );
        for (_, unit, _, attributes) in &collected {
            assert_eq!("s", unit);
            assert_eq!(&vec![KeyValue::new("stream", "rust")], attributes);
        }
        assert_eq!(times.blocked_seconds(), collected[0].2);
        assert_eq!(times.open_seconds(), collected[1].2);
        assert!(collected[0].2 >= 0.02);
        assert!(collected[1].2 >= collected[0].2);

        // the open time is frozen, so a later collection reports the same values.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(collected, collect(&provider, &exporter));
    }

    #[test]
    fn blocked_time_includes_a_wait_in_progress() {
        let times = StreamTimes::start();
        assert_eq!(0.0, times.blocked_seconds());

        times.start_blocked();
        std::thread::sleep(Duration::from_millis(20));
        let during = times.blocked_seconds();
        assert!(during >= 0.02);

        std::thread::sleep(Duration::from_millis(20));
        times.end_blocked();
        let after = times.blocked_seconds();
        assert!(after >= 0.04 && after >= during);

        // not blocked, so the blocked time doesn't increase.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(after, times.blocked_seconds());
    }

    #[test]
    fn open_time_increases_until_finished() {
        let times = StreamTimes::start();
        let first = times.open_seconds();
        std::thread::sleep(Duration::from_millis(20));
        let second = times.open_seconds();
        assert!(second >= first + 0.02);

        times.finish();
        let finished = times.open_seconds();
        assert!(finished >= second);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(finished, times.open_seconds());
    }

    #[test]
    fn stream_times_never_decrease_while_racing() {
        let times = StreamTimes::start();
        let stop = Arc::new(AtomicBool::new(false));

        let writer = std::thread::spawn({
            let times = times.clone();
            let stop = stop.clone();
            move || {
                for _ in 0..2000 {
                    times.start_blocked();
                    std::thread::yield_now();
                    times.end_blocked();
                }
                times.finish();
                stop.store(true, SeqCst);
            }
        });

        let (mut blocked, mut open) = (0.0, 0.0);
        while !stop.load(SeqCst) {
            let (next_blocked, next_open) = (times.blocked_seconds(), times.open_seconds());
            assert!(next_blocked >= blocked, "{next_blocked} < {blocked}");
            assert!(next_open >= open, "{next_open} < {open}");
            (blocked, open) = (next_blocked, next_open);
        }
        writer.join().unwrap();
        assert!(times.blocked_seconds() >= blocked);
        assert!(times.open_seconds() >= open);
    }

    #[test]
    fn blocked_wait_ending_during_a_collection_is_counted_once() {
        let times = StreamTimes::start();
        times.start_blocked();
        std::thread::sleep(Duration::from_millis(20));

        // pause a collection part way through reading the blocked time.
        let paused = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *times.0.read_pause.lock().unwrap() = Some((paused.clone(), resume.clone()));
        let reader = std::thread::spawn({
            let times = times.clone();
            move || times.blocked_seconds()
        });
        paused.wait();

        // end the wait while the collection is paused, then let the collection finish.
        let ender = std::thread::spawn({
            let times = times.clone();
            move || times.end_blocked()
        });
        std::thread::sleep(Duration::from_millis(20));
        resume.wait();
        let collected = reader.join().unwrap();
        ender.join().unwrap();

        // the wait is counted once: the final value is exactly the completed wait.
        let completed = Duration::from_nanos(times.blocked().completed).as_secs_f64();
        assert!(collected <= completed, "{collected} > {completed}");
        assert_eq!(completed, times.blocked_seconds());
        assert!(times.blocked_seconds() <= times.open_seconds());
    }
}
