use super::*;
use crate::grpc_stream::metrics::{LATENCY_BUCKETS, SIZE_BUCKETS};
use crate::grpc_stream::proto::{
    StreamStatus,
    open_dss_results_stream_server::{OpenDssResultsStream, OpenDssResultsStreamServer},
};
use crate::retry::MAX_RETRIES;

use http_body::Frame;
use ntest::timeout;
use std::any::Any;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::task::{Context, Poll, ready};
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use tonic::body::Body;
use tonic::transport::{Server, server::TcpIncoming};
use tonic::{Code, Request, Response, Status, Streaming};
use tonic_health::pb::{
    HealthCheckResponse,
    health_server::{Health, HealthServer},
};
use tower::ServiceBuilder;

const RETRY_DELAY: Duration = Duration::from_millis(10);

/// A result processor's `OpenDssResultsStream` service.
#[derive(Clone)]
struct TestResults {
    received: Arc<Mutex<Vec<Bytes>>>,
    /// How the request body ended: `Ok` on a half-close. This is recorded from the HTTP body, as
    /// tonic's `Streaming` reports a cancelled request as a clean end of stream.
    ended: Arc<Mutex<Option<Result<(), Code>>>>,
    /// The status to respond with, once the stream is half-closed.
    status: StreamStatus,
    /// Fail the call with `UNAVAILABLE` after this many messages are received.
    fail_after: Option<usize>,
    /// Don't read any messages until this is notified.
    gate: Option<Arc<Notify>>,
}

impl TestResults {
    fn new(status: StreamStatus) -> Self {
        TestResults {
            received: Arc::new(Mutex::new(Vec::new())),
            ended: Arc::new(Mutex::new(None)),
            status,
            fail_after: None,
            gate: None,
        }
    }

    fn received(&self) -> Vec<Bytes> {
        self.received.lock().unwrap().clone()
    }

    fn ended(&self) -> Option<Result<(), Code>> {
        *self.ended.lock().unwrap()
    }
}

#[tonic::async_trait]
impl OpenDssResultsStream for TestResults {
    async fn stream_results(
        &self,
        request: Request<Streaming<EncodedBatch>>,
    ) -> Result<Response<StreamSummary>, Status> {
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }

        let mut stream = request.into_inner();
        loop {
            match stream.message().await {
                Ok(Some(EncodedBatch(batch))) => {
                    let received = {
                        let mut received = self.received.lock().unwrap();
                        received.push(batch);
                        received.len()
                    };
                    if self.fail_after == Some(received) {
                        return Err(Status::unavailable("going away"));
                    }
                }
                Ok(None) => break,
                Err(status) => return Err(status),
            }
        }

        Ok(Response::new(StreamSummary {
            status: self.status as i32,
        }))
    }
}

/// A request body that records how it ended.
struct RecordingBody {
    inner: Body,
    ended: Arc<Mutex<Option<Result<(), Code>>>>,
}

impl http_body::Body for RecordingBody {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        match &frame {
            None => *self.ended.lock().unwrap() = Some(Ok(())),
            Some(Err(status)) => *self.ended.lock().unwrap() = Some(Err(status.code())),
            Some(Ok(_)) => {}
        }
        Poll::Ready(frame)
    }
}

/// A health service which responds with the given statuses in order, repeating the last one.
#[derive(Clone)]
struct TestHealth {
    statuses: Vec<ServingStatus>,
    checks: Arc<AtomicUsize>,
}

impl TestHealth {
    fn new<const N: usize>(statuses: [ServingStatus; N]) -> Self {
        TestHealth {
            statuses: Vec::from(statuses),
            checks: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn serving() -> Self {
        Self::new([ServingStatus::Serving])
    }

    fn checks(&self) -> usize {
        self.checks.load(SeqCst)
    }
}

#[tonic::async_trait]
impl Health for TestHealth {
    async fn check(
        &self,
        request: Request<HealthCheckRequest>,
    ) -> Result<Response<HealthCheckResponse>, Status> {
        assert_eq!("", request.get_ref().service);

        let check = self.checks.fetch_add(1, SeqCst);
        let status = self.statuses[check.min(self.statuses.len() - 1)];
        Ok(Response::new(HealthCheckResponse {
            status: status as i32,
        }))
    }

    type WatchStream = tokio_stream::Empty<Result<HealthCheckResponse, Status>>;

    async fn watch(
        &self,
        _: Request<HealthCheckRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        Err(Status::unimplemented("watch is not used"))
    }
}

/// A gRPC server on 127.0.0.1, running on its own runtime so it can be killed, dropping all of its
/// connections.
struct TestServer {
    address: String,
    runtime: Option<Runtime>,
}

impl TestServer {
    fn start(results: TestResults, health: TestHealth) -> TestServer {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();

        let ended = results.ended.clone();
        let record_ended =
            ServiceBuilder::new().map_request(move |request: http::Request<Body>| {
                if request.uri().path().ends_with("/StreamResults") {
                    let ended = ended.clone();
                    request.map(|inner| Body::new(RecordingBody { inner, ended }))
                } else {
                    request
                }
            });

        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            Server::builder()
                .layer(record_ended)
                .add_service(HealthServer::new(health))
                .add_service(OpenDssResultsStreamServer::new(results))
                .serve_with_incoming(TcpIncoming::from(listener))
                .await
                .unwrap();
        });

        TestServer {
            address,
            runtime: Some(runtime),
        }
    }

    fn kill(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn connect(server: &TestServer) -> GrpcResultsStream {
    GrpcResultsStream::connect(&server.address, RETRY_DELAY, None).await
}

/// Run `f` as a task, and return its panic message.
async fn expect_panic<F: Future<Output = ()> + Send + 'static>(f: F) -> String {
    match tokio::spawn(f).await {
        Ok(()) => panic!("expected a panic"),
        Err(e) => panic_message(e.into_panic()),
    }
}

fn panic_message(panic: Box<dyn Any + Send>) -> String {
    match panic.downcast::<String>() {
        Ok(message) => *message,
        Err(panic) => panic.downcast::<&str>().unwrap().to_string(),
    }
}

/// Send a message, and wait for the server to receive it.
async fn send_received(stream: &mut GrpcResultsStream, results: &TestResults) {
    let expected = results.received().len() + 1;
    stream.send(&[1]).await;
    while results.received().len() < expected {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn messages_arrive_unchanged_and_finish_returns_succeeded() {
    let results = TestResults::new(StreamStatus::Succeeded);
    let server = TestServer::start(results.clone(), TestHealth::serving());

    // these are not valid protobuf, to check nothing is decoded or re-encoded.
    let messages: [&[u8]; 3] = [&[0xff, 0xfe, 0x00, 0x01], &[], &[0x0a; 1000]];

    let mut stream = connect(&server).await;
    for msg in messages {
        stream.send(msg).await;
    }

    assert_eq!(1, stream.finish().await);
    assert_eq!(Vec::from(messages), results.received());
    assert_eq!(Some(Ok(())), results.ended());
    assert_eq!(stream.stats.messages_sent, 3);
    assert_eq!(stream.stats.bytes_sent, 1004);

    // the server kept up, so sending was never blocked.
    assert_eq!(0.0, stream.times.blocked_seconds());

    // the open time stops increasing once the stream is finished.
    let open = stream.times.open_seconds();
    assert!(open > 0.0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(open, stream.times.open_seconds());

    let times = stream.times.clone();
    stream.disconnect().await;
    assert_eq!(open, times.open_seconds());
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn finish_returns_failed() {
    let server = TestServer::start(
        TestResults::new(StreamStatus::Failed),
        TestHealth::serving(),
    );

    let mut stream = connect(&server).await;
    stream.send(&[1, 2, 3]).await;

    assert_eq!(2, stream.finish().await);
    stream.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn connect_retries_until_serving() {
    let results = TestResults::new(StreamStatus::Succeeded);
    let health = TestHealth::new([
        ServingStatus::NotServing,
        ServingStatus::NotServing,
        ServingStatus::Serving,
    ]);
    let server = TestServer::start(results.clone(), health.clone());

    let mut stream = connect(&server).await;
    assert_eq!(3, health.checks());

    stream.send(&[1]).await;
    assert_eq!(1, stream.finish().await);
    assert_eq!(vec![Bytes::from_static(&[1])], results.received());
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn connect_panics_if_never_serving() {
    let health = TestHealth::new([ServingStatus::NotServing]);
    let server = TestServer::start(TestResults::new(StreamStatus::Succeeded), health.clone());
    let address = server.address.clone();

    let message = expect_panic(async move {
        GrpcResultsStream::connect(&address, RETRY_DELAY, None).await;
    })
    .await;

    assert!(
        message.contains("failed to connect to the result processor"),
        "{message}"
    );
    assert!(message.contains("NOT_SERVING"), "{message}");
    assert_eq!(MAX_RETRIES + 1, health.checks());
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn connect_panics_if_nothing_is_listening() {
    let mut server = TestServer::start(
        TestResults::new(StreamStatus::Succeeded),
        TestHealth::serving(),
    );
    server.kill();
    let address = server.address.clone();

    let message = expect_panic(async move {
        GrpcResultsStream::connect(&address, RETRY_DELAY, None).await;
    })
    .await;

    assert!(
        message.contains("failed to connect to the result processor"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(20000)]
async fn slow_server_blocks_sender() {
    const MESSAGE_SIZE: usize = 256 * 1024;
    const MESSAGES: usize = 400;

    let gate = Arc::new(Notify::new());
    let mut results = TestResults::new(StreamStatus::Succeeded);
    results.gate = Some(gate.clone());
    let server = TestServer::start(results.clone(), TestHealth::serving());

    let mut stream = connect(&server).await;
    let times = stream.times.clone();
    let sent = Arc::new(AtomicUsize::new(0));
    let sender = tokio::spawn({
        let sent = sent.clone();
        async move {
            for i in 0..MESSAGES {
                stream.send(&[i as u8; MESSAGE_SIZE]).await;
                sent.fetch_add(1, SeqCst);
            }
            stream
        }
    });

    // the server is not reading, so sending stalls once the channel and HTTP/2 windows are full.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let stalled_at = sent.load(SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(stalled_at, sent.load(SeqCst), "sending did not stall");
    assert!(
        stalled_at < MESSAGES / 4,
        "{stalled_at} messages were buffered"
    );
    assert!(!sender.is_finished());

    // the stall is counted as blocked time while it is happening.
    let blocked = times.blocked_seconds();
    assert!(blocked > 0.4, "blocked for {blocked}s");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(times.blocked_seconds() >= blocked + 0.1);
    assert!(times.open_seconds() >= times.blocked_seconds());

    // once the server reads, everything is sent.
    gate.notify_one();
    let mut stream = sender.await.unwrap();
    assert_eq!(1, stream.finish().await);
    assert!(times.blocked_seconds() >= blocked + 0.1);

    let received = results.received();
    assert_eq!(MESSAGES, received.len());
    for (i, batch) in received.iter().enumerate() {
        assert_eq!(&[i as u8; MESSAGE_SIZE][..], &batch[..]);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn send_panics_when_server_fails_the_stream() {
    let mut results = TestResults::new(StreamStatus::Succeeded);
    results.fail_after = Some(1);
    let server = TestServer::start(results, TestHealth::serving());

    let mut stream = connect(&server).await;
    let message = expect_panic(async move {
        loop {
            stream.send(&[1, 2, 3]).await;
        }
    })
    .await;

    assert!(message.contains("failed to stream message"), "{message}");
    assert!(message.contains(&server.address), "{message}");
    assert!(message.contains("going away"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn send_panics_when_server_drops() {
    let results = TestResults::new(StreamStatus::Succeeded);
    let mut server = TestServer::start(results.clone(), TestHealth::serving());

    let mut stream = connect(&server).await;
    send_received(&mut stream, &results).await;

    server.kill();

    let message = expect_panic(async move {
        loop {
            stream.send(&[1, 2, 3]).await;
        }
    })
    .await;

    assert!(message.contains("failed to stream message"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn finish_returns_error_when_server_drops() {
    let results = TestResults::new(StreamStatus::Succeeded);
    let mut server = TestServer::start(results.clone(), TestHealth::serving());

    let mut stream = connect(&server).await;
    send_received(&mut stream, &results).await;

    server.kill();

    assert_eq!(-1, stream.finish().await);
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn finish_twice_returns_error() {
    let server = TestServer::start(
        TestResults::new(StreamStatus::Succeeded),
        TestHealth::serving(),
    );

    let mut stream = connect(&server).await;
    assert_eq!(1, stream.finish().await);
    assert_eq!(-1, stream.finish().await);
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn send_after_finish_panics() {
    let server = TestServer::start(
        TestResults::new(StreamStatus::Succeeded),
        TestHealth::serving(),
    );

    let mut stream = connect(&server).await;
    assert_eq!(1, stream.finish().await);

    let message = expect_panic(async move { stream.send(&[1]).await }).await;
    assert!(message.contains("already been finished"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn disconnect_without_finish_cancels_the_stream() {
    let results = TestResults::new(StreamStatus::Succeeded);
    let server = TestServer::start(results.clone(), TestHealth::serving());

    let mut stream = connect(&server).await;
    send_received(&mut stream, &results).await;

    let times = stream.times.clone();
    stream.disconnect().await;

    // the open time stops increasing on disconnect, even without finishing.
    let open = times.open_seconds();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(open, times.open_seconds());

    // the server must not see a half-close, which would mean the results are complete.
    while results.ended().is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(Some(Err(Code::Cancelled)), results.ended());
}

/// A meter provider which exports to memory, for checking the gRPC client metrics.
struct TestMeter {
    provider: opentelemetry_sdk::metrics::SdkMeterProvider,
    exporter: opentelemetry_sdk::metrics::InMemoryMetricExporter,
}

#[derive(Debug, PartialEq)]
enum PointValue {
    Count(u64),
    Histogram {
        count: u64,
        sum: f64,
        bounds: Vec<f64>,
    },
}

#[derive(Debug)]
struct Point {
    name: String,
    unit: String,
    attributes: Vec<(String, String)>,
    value: PointValue,
}

impl TestMeter {
    fn new() -> Self {
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        TestMeter { provider, exporter }
    }

    fn meter(&self) -> Meter {
        use opentelemetry::metrics::MeterProvider;
        self.provider.meter(METER_NAME)
    }

    /// Collect the `grpc.*` metrics.
    fn collect(&self) -> Vec<Point> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        self.exporter.reset();
        self.provider.force_flush().unwrap();

        let mut points = Vec::new();
        for resource_metrics in self.exporter.get_finished_metrics().unwrap() {
            for scope_metrics in resource_metrics.scope_metrics() {
                for metric in scope_metrics.metrics() {
                    if !metric.name().starts_with("grpc.") {
                        continue;
                    }
                    let mut add = |attributes: Vec<(String, String)>, value| {
                        points.push(Point {
                            name: metric.name().to_string(),
                            unit: metric.unit().to_string(),
                            attributes,
                            value,
                        })
                    };
                    match metric.data() {
                        AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                            for point in sum.data_points() {
                                add(
                                    attributes(point.attributes()),
                                    PointValue::Count(point.value()),
                                );
                            }
                        }
                        AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                            for point in histogram.data_points() {
                                add(
                                    attributes(point.attributes()),
                                    PointValue::Histogram {
                                        count: point.count(),
                                        sum: point.sum(),
                                        bounds: point.bounds().collect(),
                                    },
                                );
                            }
                        }
                        AggregatedMetrics::U64(MetricData::Histogram(histogram)) => {
                            for point in histogram.data_points() {
                                add(
                                    attributes(point.attributes()),
                                    PointValue::Histogram {
                                        count: point.count(),
                                        sum: point.sum() as f64,
                                        bounds: point.bounds().collect(),
                                    },
                                );
                            }
                        }
                        other => panic!("unexpected data for {}: {other:?}", metric.name()),
                    }
                }
            }
        }
        points
    }
}

fn attributes<'a>(
    attributes: impl Iterator<Item = &'a opentelemetry::KeyValue>,
) -> Vec<(String, String)> {
    let mut attributes: Vec<_> = attributes
        .map(|kv| (kv.key.to_string(), kv.value.to_string()))
        .collect();
    attributes.sort();
    attributes
}

/// The expected attributes of a point.
fn expected_attributes(
    server: &TestServer,
    method: &str,
    status: Option<&str>,
) -> Vec<(String, String)> {
    let mut attributes = vec![
        (String::from("grpc.method"), method.to_string()),
        (
            String::from("grpc.target"),
            format!("dns:///{}", server.address),
        ),
    ];
    if let Some(status) = status {
        attributes.push((String::from("grpc.status"), status.to_string()));
    }
    attributes.sort();
    attributes
}

/// Find the single point of `name` with the given attributes.
fn point<'a>(points: &'a [Point], name: &str, attributes: &[(String, String)]) -> &'a PointValue {
    let found: Vec<_> = points
        .iter()
        .filter(|point| point.name == name && point.attributes == attributes)
        .collect();
    assert_eq!(1, found.len(), "{name} {attributes:?} in {points:#?}");
    &found[0].value
}

/// Check the A66 client metrics of `calls` calls to `method` ending with `status`, with the given
/// total bytes sent and received, and return the total duration.
fn check_calls(
    points: &[Point],
    server: &TestServer,
    method: &str,
    status: &str,
    calls: u64,
    sent: f64,
    rcvd: f64,
) -> f64 {
    let ended = expected_attributes(server, method, Some(status));

    let mut durations = Vec::new();
    for (name, unit, bounds, sum) in [
        (
            "grpc.client.attempt.duration",
            "s",
            &LATENCY_BUCKETS[..],
            None,
        ),
        ("grpc.client.call.duration", "s", &LATENCY_BUCKETS[..], None),
        (
            "grpc.client.attempt.sent_total_compressed_message_size",
            "By",
            &SIZE_BUCKETS[..],
            Some(sent),
        ),
        (
            "grpc.client.attempt.rcvd_total_compressed_message_size",
            "By",
            &SIZE_BUCKETS[..],
            Some(rcvd),
        ),
    ] {
        let PointValue::Histogram {
            count,
            sum: actual_sum,
            bounds: actual_bounds,
        } = point(points, name, &ended)
        else {
            panic!("{name} is not a histogram");
        };
        assert_eq!(calls, *count, "{name}");
        assert_eq!(bounds, &actual_bounds[..], "{name}");
        match sum {
            Some(sum) => assert_eq!(sum, *actual_sum, "{name}"),
            None => durations.push(*actual_sum),
        }
        let units: Vec<_> = points
            .iter()
            .filter(|point| point.name == name)
            .map(|point| point.unit.as_str())
            .collect();
        assert!(units.iter().all(|u| *u == unit), "{name} units {units:?}");
    }

    assert!(
        points
            .iter()
            .filter(|point| point.name == "grpc.client.attempt.started")
            .all(|point| point.unit == "{attempt}")
    );

    // the attempt is the whole call, as tonic doesn't retry.
    assert_eq!(durations[0], durations[1]);
    durations[0]
}

fn attempts_started(points: &[Point], server: &TestServer, method: &str) -> u64 {
    match point(
        points,
        "grpc.client.attempt.started",
        &expected_attributes(server, method, None),
    ) {
        PointValue::Count(count) => *count,
        other => panic!("attempts started is {other:?}"),
    }
}

async fn connect_metered(server: &TestServer, meter: &TestMeter) -> GrpcResultsStream {
    GrpcResultsStream::connect(&server.address, RETRY_DELAY, Some(meter.meter())).await
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn successful_call_metrics() {
    let meter = TestMeter::new();
    let server = TestServer::start(
        TestResults::new(StreamStatus::Succeeded),
        TestHealth::serving(),
    );

    let mut stream = connect_metered(&server, &meter).await;
    let messages: [&[u8]; 3] = [&[0xff, 0xfe, 0x00, 0x01], &[], &[0x0a; 1000]];
    for msg in messages {
        stream.send(msg).await;
    }
    assert_eq!(1, stream.finish().await);
    stream.disconnect().await;

    let points = meter.collect();
    assert_eq!(1, attempts_started(&points, &server, STREAM_RESULTS_METHOD));
    assert_eq!(1, attempts_started(&points, &server, HEALTH_CHECK_METHOD));

    // a SUCCEEDED summary is 2 bytes, and so is a SERVING health check response. the health check
    // request is empty.
    let duration = check_calls(
        &points,
        &server,
        STREAM_RESULTS_METHOD,
        "OK",
        1,
        1004.0,
        2.0,
    );
    assert!(duration > 0.0);
    check_calls(&points, &server, HEALTH_CHECK_METHOD, "OK", 1, 0.0, 2.0);

    // only these 5 metrics are recorded: 2 counter points and 2 per histogram.
    assert_eq!(2 + 4 * 2, points.len(), "{points:#?}");
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn failed_summary_is_an_ok_call() {
    let meter = TestMeter::new();
    let server = TestServer::start(
        TestResults::new(StreamStatus::Failed),
        TestHealth::serving(),
    );

    let mut stream = connect_metered(&server, &meter).await;
    stream.send(&[1, 2, 3]).await;
    assert_eq!(2, stream.finish().await);

    // the call succeeded at the gRPC level; the result processor reported the failure.
    check_calls(
        &meter.collect(),
        &server,
        STREAM_RESULTS_METHOD,
        "OK",
        1,
        3.0,
        2.0,
    );
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn server_failed_call_metrics() {
    let meter = TestMeter::new();
    let mut results = TestResults::new(StreamStatus::Succeeded);
    results.fail_after = Some(1);
    let server = TestServer::start(results, TestHealth::serving());

    let mut stream = connect_metered(&server, &meter).await;
    expect_panic(async move {
        loop {
            stream.send(&[1, 2, 3]).await;
        }
    })
    .await;

    let points = meter.collect();
    assert_eq!(1, attempts_started(&points, &server, STREAM_RESULTS_METHOD));
    let PointValue::Histogram { count, sum, .. } = point(
        &points,
        "grpc.client.attempt.sent_total_compressed_message_size",
        &expected_attributes(&server, STREAM_RESULTS_METHOD, Some("UNAVAILABLE")),
    ) else {
        panic!("not a histogram");
    };
    assert_eq!(1, *count);
    // at least the message the server received was sent.
    assert!(*sum >= 3.0 && *sum % 3.0 == 0.0, "{sum}");
    check_calls(
        &points,
        &server,
        STREAM_RESULTS_METHOD,
        "UNAVAILABLE",
        1,
        *sum,
        0.0,
    );
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn cancelled_call_metrics() {
    let meter = TestMeter::new();
    let results = TestResults::new(StreamStatus::Succeeded);
    let server = TestServer::start(results.clone(), TestHealth::serving());

    let mut stream = connect_metered(&server, &meter).await;
    send_received(&mut stream, &results).await;
    stream.disconnect().await;

    check_calls(
        &meter.collect(),
        &server,
        STREAM_RESULTS_METHOD,
        "CANCELLED",
        1,
        1.0,
        0.0,
    );
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn health_check_metrics_record_every_attempt() {
    let meter = TestMeter::new();
    let health = TestHealth::new([
        ServingStatus::NotServing,
        ServingStatus::NotServing,
        ServingStatus::Serving,
    ]);
    let server = TestServer::start(TestResults::new(StreamStatus::Succeeded), health);

    let stream = connect_metered(&server, &meter).await;
    stream.disconnect().await;

    // NOT_SERVING is a successful call. each response is 2 bytes.
    let points = meter.collect();
    assert_eq!(3, attempts_started(&points, &server, HEALTH_CHECK_METHOD));
    check_calls(&points, &server, HEALTH_CHECK_METHOD, "OK", 3, 0.0, 6.0);
}

#[tokio::test(flavor = "multi_thread")]
#[timeout(10000)]
async fn health_check_metrics_when_nothing_is_listening() {
    let meter = TestMeter::new();
    let mut server = TestServer::start(
        TestResults::new(StreamStatus::Succeeded),
        TestHealth::serving(),
    );
    server.kill();
    let address = server.address.clone();
    let test_meter = meter.meter();

    expect_panic(async move {
        GrpcResultsStream::connect(&address, RETRY_DELAY, Some(test_meter)).await;
    })
    .await;

    let points = meter.collect();
    let attempts = MAX_RETRIES as u64 + 1;
    assert_eq!(
        attempts,
        attempts_started(&points, &server, HEALTH_CHECK_METHOD)
    );
    check_calls(
        &points,
        &server,
        HEALTH_CHECK_METHOD,
        "UNAVAILABLE",
        attempts,
        0.0,
        0.0,
    );
}

#[test]
fn bucket_boundaries_match_grpc_java() {
    // OpenTelemetryConstants.LATENCY_BUCKETS and SIZE_BUCKETS in grpc-java 1.71.0.
    assert_eq!(41, LATENCY_BUCKETS.len());
    assert_eq!(
        [0.0, 0.00001, 0.00005, 0.0001, 0.0003],
        LATENCY_BUCKETS[..5]
    );
    assert_eq!([10.0, 20.0, 50.0, 100.0], LATENCY_BUCKETS[37..]);
    assert_eq!(14, SIZE_BUCKETS.len());
    assert_eq!(4294967296.0, SIZE_BUCKETS[13]);
    for buckets in [&LATENCY_BUCKETS[..], &SIZE_BUCKETS[..]] {
        assert!(buckets.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
