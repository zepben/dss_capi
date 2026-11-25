use opentelemetry::global;
use opentelemetry_otlp::MetricExporter;
use opentelemetry_sdk::{Resource, metrics::SdkMeterProvider};
use std::error::Error;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Mutex, Once, mpsc};
use std::thread;
use std::time::Duration;
use tracing::{debug, warn};

/// Has this library initialised logging yet?
pub static LOGGING_INITIALISED: Mutex<bool> = Mutex::new(false);

pub fn initialise_logging() {
    if let Err(e) = try_enable_logging::<DefaultLogging>() {
        warn!(
            "tracing or logging already initialised. it may have been initialised by another library: {e}"
        )
    }
}

pub fn try_enable_logging<L: LoggingProvider>() -> Result<(), Box<dyn Error>> {
    L::enable()
}

/// Initialise OpenTelemetry metrics over otlp-grpc. If monitoring is not enabled in the environment
/// then metrics will not be exported, and a noop implementation used.
pub fn initialise_metrics() -> Option<SdkMeterProvider> {
    if std::env::var("ZEPBEN_OPENTELEMETRY_ENABLED") != Ok(String::from("1")) {
        debug!("opentelemetry disabled. no metrics will be emitted");
        return None;
    }

    // the exporter is always gRPC (tonic), so `OTEL_EXPORTER_OTLP_PROTOCOL` is ignored. the endpoint,
    // headers and timeout are picked up from environment variables.
    let exporter = match MetricExporter::builder().with_tonic().build() {
        Ok(provider) => provider,
        Err(e) => {
            warn!("failed to initialise metrics: {e}");
            return None;
        }
    };
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(Resource::builder().with_service_name("executor").build())
        .build();

    global::set_meter_provider(provider.clone());
    flush_metrics_on_panic(&provider);
    Some(provider)
}

/// The meter provider flushed by the panic hook. This is the most recently initialised provider.
static PANIC_FLUSH_PROVIDER: Mutex<Option<SdkMeterProvider>> = Mutex::new(None);
static INSTALL_PANIC_HOOK: Once = Once::new();

/// Is a flush in progress? Flushes are skipped while one is in progress, so a panic during a flush
/// does not try to flush again.
static FLUSHING: AtomicBool = AtomicBool::new(false);

/// The name of the SDK's periodic reader thread, which collects and exports metrics. A flush waits
/// for this thread to export, so a panic on it must not flush: the flush could not complete, and
/// would only wait out `FLUSH_TIMEOUT`.
const READER_THREAD_NAME: &str = "OpenTelemetry.Metrics.PeriodicReader";

/// How long to wait for a flush. `force_flush` has no timeout of its own, and can block for minutes
/// on an unreachable collector, or forever if the panic is on the only tokio worker thread.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// Flush `provider` on every panic, so metrics are exported even though a panic through
/// `extern "C"` aborts the process. The panic hook is installed once. It calls the previous (or
/// default) hook first, so the panic message is printed even if the flush times out.
pub fn flush_metrics_on_panic(provider: &SdkMeterProvider) {
    if let Ok(mut panic_flush_provider) = PANIC_FLUSH_PROVIDER.lock() {
        *panic_flush_provider = Some(provider.clone());
    }

    INSTALL_PANIC_HOOK.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            previous(info);
            flush_panic_provider();
        }));
    });
}

fn flush_panic_provider() {
    if thread::current().name() == Some(READER_THREAD_NAME) {
        return;
    }

    // never wait for the lock: the panic may have happened while it was held.
    let provider = match PANIC_FLUSH_PROVIDER.try_lock() {
        Ok(provider) => provider.clone(),
        Err(_) => return,
    };

    if let Some(provider) = provider {
        flush_metrics(&provider);
    }
}

/// Flush the given provider, logging any failure. This waits at most `FLUSH_TIMEOUT`, and is
/// skipped if a flush is already in progress.
pub fn flush_metrics(provider: &SdkMeterProvider) {
    if FLUSHING.swap(true, SeqCst) {
        warn!("skipping metrics flush, as a flush is already in progress");
        return;
    }

    // clear the flag once the flush is done, even if it panics or outlives the timeout, so flushes
    // never pile up behind a stuck one.
    struct Flushing;
    impl Drop for Flushing {
        fn drop(&mut self) {
            FLUSHING.store(false, SeqCst);
        }
    }
    let flushing = Flushing;

    // flush on a separate thread, as `force_flush` can block indefinitely.
    let (result_tx, result_rx) = mpsc::channel();
    let provider = provider.clone();
    let spawned = thread::Builder::new()
        .name(String::from("rmqstream-metrics-flush"))
        .spawn(move || {
            let _flushing = flushing;
            let _ = result_tx.send(provider.force_flush());
        });
    if let Err(e) = spawned {
        warn!("failed to flush metrics: {e}");
        return;
    }

    match result_rx.recv_timeout(FLUSH_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("failed to flush metrics: {e}"),
        Err(mpsc::RecvTimeoutError::Timeout) => warn!(
            "failed to flush metrics: timed out after {}ms",
            FLUSH_TIMEOUT.as_millis()
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            warn!("failed to flush metrics: flush panicked")
        }
    }
}

/// This allows us to abstract over enabling logging, and test that logging is
/// enabled
pub trait LoggingProvider {
    fn enable() -> Result<(), Box<dyn Error>>;
}

pub struct DefaultLogging;

impl LoggingProvider for DefaultLogging {
    fn enable() -> Result<(), Box<dyn Error>> {
        let initialised = *LOGGING_INITIALISED.lock()?;

        if !initialised {
            tracing_subscriber::fmt::init();
            *LOGGING_INITIALISED.lock()? = true;
        }

        Ok(())
    }
}

#[cfg(test)]
pub struct MockLogging;

#[cfg(test)]
impl LoggingProvider for MockLogging {
    fn enable() -> Result<(), Box<dyn Error>> {
        if !*LOGGING_INITIALISED.lock()? {
            *LOGGING_INITIALISED.lock()? = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        metrics::{
            PeriodicReader, Temporality, data::ResourceMetrics, exporter::PushMetricExporter,
        },
    };
    use std::os::unix::process::CommandExt;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::process::ExitStatus;
    use std::time::Duration;
    use std::{error::Error, sync::Mutex};

    /// This allows us to synchronise our tests for tracing initialisation. We use
    /// this to make sure only one tracing initialisation test runs at a once.
    static SYNC_INITIALISE_TRACING: Mutex<()> = Mutex::new(());

    fn test_logging(test: impl Fn() -> Result<(), Box<dyn Error>>) -> Result<(), Box<dyn Error>> {
        let sync = SYNC_INITIALISE_TRACING.lock()?;
        reset()?;
        test()?;
        drop(sync);
        Ok(())
    }

    fn reset() -> Result<(), Box<dyn Error>> {
        *LOGGING_INITIALISED.lock()? = false;
        Ok(())
    }

    #[test]
    fn initialise_logging_sets_global_var() -> Result<(), Box<dyn Error>> {
        test_logging(|| {
            assert!(!*LOGGING_INITIALISED.lock()?);
            try_enable_logging::<MockLogging>()?;
            assert!(*LOGGING_INITIALISED.lock()?);
            Ok(())
        })
    }

    /// Test that `try_enable_logging` handles being called twice, without throwing
    /// errors
    #[test]
    fn initialise_logging_twice() -> Result<(), Box<dyn Error>> {
        test_logging(|| {
            assert!(!*LOGGING_INITIALISED.lock()?);
            try_enable_logging::<MockLogging>()?;
            assert!(*LOGGING_INITIALISED.lock()?);
            try_enable_logging::<MockLogging>()?;
            Ok(())
        })
    }

    /// The environment variable selecting the scenario run by [panic_hook_child].
    const CHILD_SCENARIO: &str = "RMQSTREAM_PANIC_HOOK_SCENARIO";

    /// Prints the names of exported metrics to stderr, so the parent process can see what a child
    /// exported before it aborted.
    #[derive(Debug)]
    struct StderrExporter {
        /// Never finish exporting, as an unreachable collector might.
        hang: bool,
    }

    impl PushMetricExporter for StderrExporter {
        async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
            if self.hang {
                thread::sleep(Duration::from_secs(3600));
            }
            for scope_metrics in metrics.scope_metrics() {
                for metric in scope_metrics.metrics() {
                    eprintln!("EXPORTED {}", metric.name());
                }
            }
            Ok(())
        }

        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }

        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            Ok(())
        }

        fn temporality(&self) -> Temporality {
            Temporality::Cumulative
        }
    }

    /// Panic through `extern "C"`, which aborts, as a panic in the C ABI functions does.
    extern "C" fn panic_in_extern_c() {
        panic!("intentional panic");
    }

    /// Run in a child process by the panic hook tests, as the panic hook is global and a scenario
    /// may abort the process.
    #[test]
    #[ignore = "run in a child process by the panic hook tests"]
    fn panic_hook_child() {
        let Ok(scenario) = std::env::var(CHILD_SCENARIO) else {
            return;
        };

        // the interval is long, so metrics are only exported by a flush.
        let exporter = StderrExporter {
            hang: scenario == "hung_export",
        };
        let reader = PeriodicReader::builder(exporter)
            .with_interval(Duration::from_secs(3600))
            .build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        let counter = provider
            .meter("results_stream")
            .u64_counter("test_counter")
            .build();
        counter.add(1, &[]);

        flush_metrics_on_panic(&provider);

        match scenario.as_str() {
            "abort" | "hung_export" => panic_in_extern_c(),
            "reader_thread" => {
                let panicked = thread::Builder::new()
                    .name(READER_THREAD_NAME.to_string())
                    .spawn(|| panic!("intentional panic on the reader thread"))
                    .unwrap()
                    .join();
                assert!(panicked.is_err());
            }
            "while_flushing" => {
                FLUSHING.store(true, SeqCst);
                let panicked = panic::catch_unwind(|| panic!("intentional panic while flushing"));
                assert!(panicked.is_err());
                FLUSHING.store(false, SeqCst);
            }
            _ => panic!("unknown scenario {scenario}"),
        }
        eprintln!("CHILD DONE");
    }

    /// Run [panic_hook_child] with the given scenario, returning its exit status, and its stderr.
    fn run_child(scenario: &str) -> (ExitStatus, String) {
        let mut command = Command::new(std::env::current_exe().unwrap());

        // the abort scenario must not leave a core dump behind.
        // SAFETY: setrlimit is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                let no_core = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &no_core) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let output = command
            .args([
                "monitoring::tests::panic_hook_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_SCENARIO, scenario)
            .output()
            .unwrap();
        (
            output.status,
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }

    #[test]
    fn panic_hook_flushes_metrics_before_abort() {
        let (status, stderr) = run_child("abort");

        assert_eq!(Some(libc::SIGABRT), status.signal(), "{stderr}");
        assert!(!stderr.contains("CHILD DONE"), "{stderr}");
        assert!(stderr.contains("intentional panic"), "{stderr}");
        assert!(stderr.contains("EXPORTED test_counter"), "{stderr}");
    }

    #[test]
    fn panic_hook_flush_is_bounded() {
        let start = std::time::Instant::now();
        let (status, stderr) = run_child("hung_export");

        // the panic message is printed before flushing, and the abort happens once the flush
        // times out.
        assert_eq!(Some(libc::SIGABRT), status.signal(), "{stderr}");
        assert!(stderr.contains("intentional panic"), "{stderr}");
        assert!(!stderr.contains("EXPORTED"), "{stderr}");
        assert!(start.elapsed() >= FLUSH_TIMEOUT);
        assert!(start.elapsed() < FLUSH_TIMEOUT * 4);
    }

    #[test]
    fn panic_hook_does_not_flush_on_the_reader_thread() {
        let (status, stderr) = run_child("reader_thread");

        assert!(status.success(), "{stderr}");
        assert!(
            stderr.contains("intentional panic on the reader thread"),
            "{stderr}"
        );
        assert!(!stderr.contains("EXPORTED"), "{stderr}");
    }

    #[test]
    fn panic_hook_does_not_flush_while_flushing() {
        let (status, stderr) = run_child("while_flushing");

        assert!(status.success(), "{stderr}");
        assert!(
            stderr.contains("intentional panic while flushing"),
            "{stderr}"
        );
        assert!(!stderr.contains("EXPORTED"), "{stderr}");
    }
}
