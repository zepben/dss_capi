use bytes::Bytes;
use opentelemetry::{global, metrics::Meter};
use prost::Message;
use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tonic::Code;
use tonic::transport::{Channel, Endpoint};
use tonic_health::pb::{
    HealthCheckRequest, health_check_response::ServingStatus, health_client::HealthClient,
};
use tracing::{debug, error, info, warn};

use crate::{
    grpc_stream::{
        codec::EncodedBatch,
        metrics::{GrpcClientMetrics, HEALTH_CHECK_METHOD, STREAM_RESULTS_METHOD},
        proto::{StreamSummary, open_dss_results_stream_client::OpenDssResultsStreamClient},
    },
    retry::{BACKOFF_DELAY, with_retries_from},
    stats::{METER_NAME, Stats, StreamTimes},
};

pub mod codec;
pub mod metrics;

#[allow(dead_code, clippy::all)]
pub mod proto {
    tonic::include_proto!("zepben.protobuf.hc.opendss");
}

/// The number of batches that can be queued for the stream before [GrpcResultsStream::send] blocks.
/// gRPC flow control provides backpressure beyond this, so this is kept small.
const CHANNEL_CAPACITY: usize = 16;

/// The timeout for each attempt to connect to, and health check, the result processor.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The timeout when waiting for an unfinished stream to be cancelled.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// The outcome of the `StreamResults` call.
type CallResult = Result<tonic::Response<StreamSummary>, tonic::Status>;

/// A client stream of results to the result processor's `OpenDssResultsStream` gRPC service.
pub struct GrpcResultsStream {
    /// The address of the result processor, used for logging.
    address: String,
    /// The sending side of the request stream. Dropping this half-closes the stream.
    sender: Option<mpsc::Sender<EncodedBatch>>,
    /// The task running the `StreamResults` call. `None` once the call's result has been taken.
    call: Option<JoinHandle<CallResult>>,
    stats: Arc<Stats>,
    times: StreamTimes,
}

impl GrpcResultsStream {
    /// Connect to the result processor at `address` (`host:port`), and open the results stream.
    ///
    /// # Panics
    ///
    /// This function panics if the result processor is not healthy after retries.
    pub async fn new(address: &str) -> GrpcResultsStream {
        Self::connect(address, BACKOFF_DELAY, None).await
    }

    /// As [GrpcResultsStream::new], with the given initial delay between connection attempts, and
    /// the meter to record metrics with (the global `results_stream` meter if `None`).
    pub(crate) async fn connect(
        address: &str,
        initial_retry_delay: Duration,
        meter: Option<Meter>,
    ) -> GrpcResultsStream {
        debug!("connecting to gRPC results stream at {address}");

        // inflight messages are not tracked for gRPC, as there are no per-message confirmations.
        // the stats are created first, as that initialises the global meter provider.
        let (inflight_tx, _) = watch::channel(0);
        let stats = Arc::new(Stats::new(inflight_tx));
        let meter = meter.unwrap_or_else(|| global::meter(METER_NAME));
        let metrics = GrpcClientMetrics::new(&meter, address);

        let endpoint = match Endpoint::from_shared(format!("http://{address}")) {
            Ok(endpoint) => endpoint.connect_timeout(CONNECT_TIMEOUT),
            Err(e) => panic!("invalid result processor address `{address}`: {e}"),
        };

        let channel = match with_retries_from(
            initial_retry_delay,
            "connecting to the result processor",
            |_: &String| true,
            || {},
            || connect_healthy(&endpoint, &metrics),
        )
        .await
        {
            Ok(channel) => channel,
            Err(e) => panic!("failed to connect to the result processor at {address}: {e}"),
        };

        let (sender, receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let mut client = OpenDssResultsStreamClient::new(channel);

        // bytes are counted as messages are taken from the request stream to be sent. the call is
        // recorded when it ends, or as cancelled if the task is aborted.
        let mut call_metrics = metrics.start_call(STREAM_RESULTS_METHOD);
        let sent = call_metrics.sent();
        let requests = ReceiverStream::new(receiver).map(move |batch: EncodedBatch| {
            sent.fetch_add(batch.0.len() as u64, std::sync::atomic::Ordering::SeqCst);
            batch
        });
        let call = tokio::spawn(async move {
            let result = client.stream_results(requests).await;
            match &result {
                Ok(response) => {
                    call_metrics.add_rcvd(response.get_ref().encoded_len());
                    call_metrics.end(Code::Ok);
                }
                Err(status) => call_metrics.end(status.code()),
            }
            result
        });

        info!("connected to gRPC results stream at {address}");

        let times = StreamTimes::start();
        times.register(&meter);

        GrpcResultsStream {
            address: address.to_string(),
            sender: Some(sender),
            call: Some(call),
            stats,
            times,
        }
    }

    /// Send a message to the results stream. This blocks while the result processor is behind,
    /// under gRPC flow control.
    ///
    /// # Panics
    ///
    /// This function panics if the stream has failed, or has already been finished.
    pub async fn send(&mut self, msg: &[u8]) {
        let Some(sender) = self.sender.as_ref() else {
            panic!(
                "failed to stream message to {}: the stream has already been finished",
                self.address
            )
        };

        let start = Instant::now();
        let batch = EncodedBatch(Bytes::copy_from_slice(msg));

        // only the wait for space in the channel is recorded as blocked time, which is when the
        // result processor is behind. try sending without waiting first, to tell when that is.
        let result = match sender.try_send(batch) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(batch)) => {
                self.times.start_blocked();
                let result = sender.send(batch).await.map_err(|_| ());
                self.times.end_blocked();
                result
            }
            Err(TrySendError::Closed(_)) => Err(()),
        };
        self.stats.add_busy(start.elapsed()).await;

        match result {
            Ok(()) => {
                self.stats.messages_sent.add(1);
                self.stats.bytes_sent.add(msg.len() as u64);
            }
            Err(_) => {
                // the request stream has been dropped, so the call has ended. find out why.
                let outcome = describe(&self.call_result().await);
                self.times.finish();

                // metrics are flushed by the panic hook.
                self.stats.messages_failed.add(1);
                error!(
                    "failed to stream message to {} after sending {} messages ({} bytes): {outcome}",
                    self.address,
                    self.stats.messages_sent.get(),
                    self.stats.bytes_sent.get(),
                );
                panic!("failed to stream message to {}: {outcome}", self.address)
            }
        }
    }

    /// Half-close the results stream, and wait for the result processor's [StreamSummary].
    ///
    /// Returns the `StreamStatus` value of the summary, or -1 if the stream failed.
    pub async fn finish(&mut self) -> i32 {
        if self.sender.take().is_none() {
            error!("gRPC results stream to {} already finished", self.address);
            return -1;
        }

        let result = self.call_result().await;
        self.times.finish();

        match result {
            Ok(response) => {
                let summary = response.into_inner();
                info!(
                    "finished gRPC results stream to {} with status {} after sending {} messages ({} bytes)",
                    self.address,
                    status_name(summary.status),
                    self.stats.messages_sent.get(),
                    self.stats.bytes_sent.get(),
                );
                summary.status
            }
            Err(status) => {
                error!(
                    "gRPC results stream to {} failed after sending {} messages ({} bytes): {status}",
                    self.address,
                    self.stats.messages_sent.get(),
                    self.stats.bytes_sent.get(),
                );
                -1
            }
        }
    }

    /// Release the results stream. If the stream was not finished, it is cancelled rather than
    /// half-closed, so the result processor does not treat the results as complete.
    pub async fn disconnect(mut self) {
        if let Some(call) = self.call.take() {
            if self.sender.is_some() {
                warn!(
                    "gRPC results stream to {} was not finished, cancelling it",
                    self.address
                );
            }

            // cancel the call, which resets the stream. the sender must not be dropped until the
            // request stream has been dropped by the reset, as dropping it first could half-close
            // the stream, which looks like a successful end of results to the result processor.
            call.abort();
            let _ = call.await;
            if let Some(sender) = self.sender.as_ref()
                && timeout(CANCEL_TIMEOUT, sender.closed()).await.is_err()
            {
                error!(
                    "timed out waiting for gRPC results stream to {} to be cancelled",
                    self.address
                );
            }
        }
        self.sender = None;
        self.times.finish();

        info!("disconnected from gRPC results stream to {}", self.address);
        self.stats.flush();
        self.stats.log_summary().await;
    }

    /// Wait for, and take, the result of the `StreamResults` call.
    async fn call_result(&mut self) -> CallResult {
        match self.call.take() {
            Some(call) => call.await.unwrap_or_else(|e| {
                Err(tonic::Status::unknown(format!(
                    "results stream task failed: {e}"
                )))
            }),
            None => Err(tonic::Status::failed_precondition(
                "results stream has already ended",
            )),
        }
    }
}

/// Connect to the result processor, and check that it is serving. Each attempt is recorded as a
/// health check call, including connecting, as a grpc-java call includes picking a subchannel.
async fn connect_healthy(
    endpoint: &Endpoint,
    metrics: &GrpcClientMetrics,
) -> Result<Channel, String> {
    let mut call = metrics.start_call(HEALTH_CHECK_METHOD);

    let channel = match endpoint.connect().await {
        Ok(channel) => channel,
        Err(e) => {
            call.end(Code::Unavailable);
            return Err(error_chain(&e));
        }
    };

    let request = HealthCheckRequest {
        service: String::new(),
    };
    call.add_sent(request.encoded_len());
    let mut client = HealthClient::new(channel.clone());
    let response = match timeout(CONNECT_TIMEOUT, client.check(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(status)) => {
            call.end(status.code());
            return Err(format!("health check failed: {status}"));
        }
        Err(_) => {
            call.end(Code::DeadlineExceeded);
            return Err(String::from("timed out waiting for health check"));
        }
    };
    call.add_rcvd(response.get_ref().encoded_len());
    call.end(Code::Ok);

    match response.into_inner().status() {
        ServingStatus::Serving => Ok(channel),
        status => Err(format!("health status is {}", status.as_str_name())),
    }
}

/// Describe how a stream ended, when it was not expected to have ended.
fn describe(result: &CallResult) -> String {
    match result {
        Ok(response) => format!(
            "the result processor ended the stream early with status {}",
            status_name(response.get_ref().status)
        ),
        Err(status) => status.to_string(),
    }
}

fn status_name(status: i32) -> String {
    match proto::StreamStatus::try_from(status) {
        Ok(status) => status.as_str_name().to_string(),
        Err(_) => status.to_string(),
    }
}

/// Format an error with all of its sources, as transport errors are not descriptive by themselves.
fn error_chain(e: &dyn Error) -> String {
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(e) = source {
        message.push_str(&format!(": {e}"));
        source = e.source();
    }
    message
}

#[cfg(test)]
mod tests;
