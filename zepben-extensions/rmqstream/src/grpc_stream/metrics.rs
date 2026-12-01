//! gRPC client metrics, as defined by [gRFC A66](https://github.com/grpc/proposal/blob/master/A66-otel-stats.md).
//!
//! tonic has no OpenTelemetry instrumentation, so these are recorded by hand. The names, units,
//! instrument types, attributes and bucket boundaries match grpc-java's `grpc-opentelemetry`
//! (`GrpcOpenTelemetry.createMetricInstruments` and `OpenTelemetryConstants` in 1.71.0), so the Rust
//! and JVM producers' series line up. tonic does not retry, so each call has a single attempt.

use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram, Meter},
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Instant;
use tonic::Code;

/// The full method name of the results stream call.
pub const STREAM_RESULTS_METHOD: &str =
    "zepben.protobuf.hc.opendss.OpenDssResultsStream/StreamResults";

/// The full method name of the health check call.
pub const HEALTH_CHECK_METHOD: &str = "grpc.health.v1.Health/Check";

const METHOD_KEY: &str = "grpc.method";
const TARGET_KEY: &str = "grpc.target";
const STATUS_KEY: &str = "grpc.status";

/// The latency bucket boundaries, in seconds (`OpenTelemetryConstants.LATENCY_BUCKETS`).
pub const LATENCY_BUCKETS: [f64; 41] = [
    0.0, 0.00001, 0.00005, 0.0001, 0.0003, 0.0006, 0.0008, 0.001, 0.002, 0.003, 0.004, 0.005,
    0.006, 0.008, 0.01, 0.013, 0.016, 0.02, 0.025, 0.03, 0.04, 0.05, 0.065, 0.08, 0.1, 0.13, 0.16,
    0.2, 0.25, 0.3, 0.4, 0.5, 0.65, 0.8, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0,
];

/// The size bucket boundaries, in bytes (`OpenTelemetryConstants.SIZE_BUCKETS`).
pub const SIZE_BUCKETS: [f64; 14] = [
    0.0,
    1024.0,
    2048.0,
    4096.0,
    16384.0,
    65536.0,
    262144.0,
    1048576.0,
    4194304.0,
    16777216.0,
    67108864.0,
    268435456.0,
    1073741824.0,
    4294967296.0,
];

/// The A66 client instruments, for calls to one target.
#[derive(Clone)]
pub struct GrpcClientMetrics {
    target: String,
    attempt_started: Counter<u64>,
    attempt_duration: Histogram<f64>,
    attempt_sent_size: Histogram<u64>,
    attempt_rcvd_size: Histogram<u64>,
    call_duration: Histogram<f64>,
}

impl GrpcClientMetrics {
    /// Create the instruments for calls to `address` (`host:port`).
    pub fn new(meter: &Meter, address: &str) -> Self {
        GrpcClientMetrics {
            target: target(address),
            attempt_started: meter
                .u64_counter("grpc.client.attempt.started")
                .with_unit("{attempt}")
                .with_description("Number of client call attempts started")
                .build(),
            attempt_duration: meter
                .f64_histogram("grpc.client.attempt.duration")
                .with_unit("s")
                .with_description("Time taken to complete a client call attempt")
                .with_boundaries(LATENCY_BUCKETS.to_vec())
                .build(),
            attempt_sent_size: meter
                .u64_histogram("grpc.client.attempt.sent_total_compressed_message_size")
                .with_unit("By")
                .with_description("Compressed message bytes sent per client call attempt")
                .with_boundaries(SIZE_BUCKETS.to_vec())
                .build(),
            attempt_rcvd_size: meter
                .u64_histogram("grpc.client.attempt.rcvd_total_compressed_message_size")
                .with_unit("By")
                .with_description("Compressed message bytes received per call attempt")
                .with_boundaries(SIZE_BUCKETS.to_vec())
                .build(),
            call_duration: meter
                .f64_histogram("grpc.client.call.duration")
                .with_unit("s")
                .with_description(
                    "Time taken by gRPC to complete an RPC from application's perspective",
                )
                .with_boundaries(LATENCY_BUCKETS.to_vec())
                .build(),
        }
    }

    /// Start a call (and its single attempt) to `method`.
    pub fn start_call(&self, method: &'static str) -> CallMetrics {
        self.attempt_started.add(
            1,
            &[
                KeyValue::new(METHOD_KEY, method),
                KeyValue::new(TARGET_KEY, self.target.clone()),
            ],
        );

        CallMetrics {
            metrics: self.clone(),
            method,
            started: Instant::now(),
            sent: Arc::new(AtomicU64::new(0)),
            rcvd: 0,
            ended: false,
        }
    }
}

/// The metrics for a single call. The call is recorded when it ends, or as `CANCELLED` if it is
/// dropped first, e.g. when the call is aborted.
pub struct CallMetrics {
    metrics: GrpcClientMetrics,
    method: &'static str,
    started: Instant,
    /// The bytes of request messages sent. This is shared, so it can be counted as messages are
    /// taken from the request stream.
    sent: Arc<AtomicU64>,
    rcvd: u64,
    ended: bool,
}

impl CallMetrics {
    /// A counter of the bytes of request messages sent.
    pub fn sent(&self) -> Arc<AtomicU64> {
        self.sent.clone()
    }

    pub fn add_sent(&self, bytes: usize) {
        self.sent.fetch_add(bytes as u64, SeqCst);
    }

    pub fn add_rcvd(&mut self, bytes: usize) {
        self.rcvd += bytes as u64;
    }

    /// End the call with the given status.
    pub fn end(mut self, code: Code) {
        self.record(code);
    }

    fn record(&mut self, code: Code) {
        if self.ended {
            return;
        }
        self.ended = true;

        let duration = self.started.elapsed().as_secs_f64();
        let attributes = [
            KeyValue::new(METHOD_KEY, self.method),
            KeyValue::new(TARGET_KEY, self.metrics.target.clone()),
            KeyValue::new(STATUS_KEY, status_name(code)),
        ];

        self.metrics.attempt_duration.record(duration, &attributes);
        self.metrics
            .attempt_sent_size
            .record(self.sent.load(SeqCst), &attributes);
        self.metrics
            .attempt_rcvd_size
            .record(self.rcvd, &attributes);
        self.metrics.call_duration.record(duration, &attributes);
    }
}

impl Drop for CallMetrics {
    fn drop(&mut self) {
        self.record(Code::Cancelled);
    }
}

/// The canonical target URI for `address`. grpc-java resolves a `host:port` target with the
/// default `dns` scheme, and records it as `dns:///host:port`.
fn target(address: &str) -> String {
    format!("dns:///{address}")
}

/// The status code name, as grpc-java records it (`Status.Code.toString()`).
pub fn status_name(code: Code) -> &'static str {
    match code {
        Code::Ok => "OK",
        Code::Cancelled => "CANCELLED",
        Code::Unknown => "UNKNOWN",
        Code::InvalidArgument => "INVALID_ARGUMENT",
        Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        Code::NotFound => "NOT_FOUND",
        Code::AlreadyExists => "ALREADY_EXISTS",
        Code::PermissionDenied => "PERMISSION_DENIED",
        Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        Code::FailedPrecondition => "FAILED_PRECONDITION",
        Code::Aborted => "ABORTED",
        Code::OutOfRange => "OUT_OF_RANGE",
        Code::Unimplemented => "UNIMPLEMENTED",
        Code::Internal => "INTERNAL",
        Code::Unavailable => "UNAVAILABLE",
        Code::DataLoss => "DATA_LOSS",
        Code::Unauthenticated => "UNAUTHENTICATED",
    }
}
