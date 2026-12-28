use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Instant;

use actix_web::HttpResponse;
use actix_web::body::{BodySize, MessageBody};
use aster_forge_webdav::observe::{
    DavEvent, DavOperationObservations, DavProtocolFailureClass, DavResponseStart, DavStreamOutcome,
};
use aster_forge_webdav::wire::request::DavRequestHead;

tokio::task_local! {
    static ACTIVE: Arc<DavObservation>;
}

const UNCOLLECTED: u64 = u64::MAX;

pub(crate) struct DavObservation {
    request_head: DavRequestHead,
    started_at: Instant,
    status: AtomicU16,
    published: AtomicBool,
    response_started: AtomicBool,
    bytes_received: AtomicU64,
    bytes_sent: AtomicU64,
    requested_ranges: AtomicU64,
    served_ranges: AtomicU64,
    resources: AtomicU64,
    backend_open_count: AtomicU64,
    backend_call_count: AtomicU64,
}

impl DavObservation {
    pub(crate) fn new(request_head: DavRequestHead, started_at: Instant) -> Arc<Self> {
        Arc::new(Self {
            request_head,
            started_at,
            status: AtomicU16::new(500),
            published: AtomicBool::new(false),
            response_started: AtomicBool::new(false),
            bytes_received: AtomicU64::new(UNCOLLECTED),
            bytes_sent: AtomicU64::new(0),
            requested_ranges: AtomicU64::new(UNCOLLECTED),
            served_ranges: AtomicU64::new(UNCOLLECTED),
            resources: AtomicU64::new(UNCOLLECTED),
            backend_open_count: AtomicU64::new(UNCOLLECTED),
            backend_call_count: AtomicU64::new(UNCOLLECTED),
        })
    }

    pub(crate) fn add_bytes_received(&self, count: u64) {
        add_observation(&self.bytes_received, count);
    }

    pub(crate) fn set_ranges(&self, requested: u64, served: u64) {
        self.requested_ranges.store(requested, Ordering::Relaxed);
        self.served_ranges.store(served, Ordering::Relaxed);
    }

    pub(crate) fn add_resource(&self) {
        self.add_resources(1);
    }

    pub(crate) fn add_resources(&self, count: u64) {
        add_observation(&self.resources, count);
    }

    pub(crate) fn add_backend_open(&self) {
        add_observation(&self.backend_open_count, 1);
        add_observation(&self.backend_call_count, 1);
    }

    pub(crate) fn add_backend_call(&self) {
        add_observation(&self.backend_call_count, 1);
    }

    fn publish(&self, stream: DavStreamOutcome) {
        if self.published.swap(true, Ordering::AcqRel) {
            return;
        }
        let status = self.status.load(Ordering::Relaxed);
        let observations = DavOperationObservations {
            bytes_received: collected(&self.bytes_received),
            bytes_sent: collected(&self.bytes_sent),
            requested_ranges: collected(&self.requested_ranges),
            served_ranges: collected(&self.served_ranges),
            resources: collected(&self.resources),
            backend_open_count: collected(&self.backend_open_count),
            backend_call_count: collected(&self.backend_call_count),
            protocol_failure: protocol_failure(status, stream),
            stream: Some(stream),
        };
        let event = DavEvent::completed_with_observations(
            &self.request_head,
            status,
            self.started_at.elapsed(),
            None,
            observations,
        );
        publish_event(&event);
    }
}

fn publish_event(event: &DavEvent) {
    let destination = event
        .destination
        .as_ref()
        .map(|path| path.as_str())
        .unwrap_or("");
    match event.outcome {
        aster_forge_webdav::observe::DavEventOutcome::Succeeded { status } => tracing::debug!(
            operation = ?event.operation,
            source = %event.source.as_str(),
            destination,
            status,
            elapsed_ms = event.elapsed.as_millis(),
            bytes_received = ?event.observations.bytes_received,
            bytes_sent = ?event.observations.bytes_sent,
            requested_ranges = ?event.observations.requested_ranges,
            served_ranges = ?event.observations.served_ranges,
            resources = ?event.observations.resources,
            backend_open_count = ?event.observations.backend_open_count,
            backend_call_count = ?event.observations.backend_call_count,
            protocol_failure = ?event.observations.protocol_failure,
            stream = ?event.observations.stream,
            "WebDAV operation completed"
        ),
        aster_forge_webdav::observe::DavEventOutcome::Failed {
            status,
            backend_error,
        } => tracing::debug!(
            operation = ?event.operation,
            source = %event.source.as_str(),
            destination,
            status,
            backend_error = ?backend_error,
            elapsed_ms = event.elapsed.as_millis(),
            bytes_received = ?event.observations.bytes_received,
            bytes_sent = ?event.observations.bytes_sent,
            requested_ranges = ?event.observations.requested_ranges,
            served_ranges = ?event.observations.served_ranges,
            resources = ?event.observations.resources,
            backend_open_count = ?event.observations.backend_open_count,
            backend_call_count = ?event.observations.backend_call_count,
            protocol_failure = ?event.observations.protocol_failure,
            stream = ?event.observations.stream,
            "WebDAV operation failed"
        ),
    }
}

pub(crate) async fn scope<F: std::future::Future>(
    observation: Arc<DavObservation>,
    future: F,
) -> F::Output {
    ACTIVE.scope(observation, future).await
}

pub(crate) fn current() -> Option<Arc<DavObservation>> {
    ACTIVE.try_with(Arc::clone).ok()
}

// Observation is non-authoritative fire-and-forget; direct handlers and background tasks without
// an ACTIVE scope intentionally skip these updates.
pub(crate) fn add_bytes_received(count: usize) {
    if let Ok(count) = u64::try_from(count) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "observation without an ACTIVE scope is intentionally skipped"
        )]
        let _ = ACTIVE.try_with(|observation| observation.add_bytes_received(count));
    }
}

pub(crate) fn set_ranges(requested: usize, served: usize) {
    if let (Ok(requested), Ok(served)) = (u64::try_from(requested), u64::try_from(served)) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "observation without an ACTIVE scope is intentionally skipped"
        )]
        let _ = ACTIVE.try_with(|observation| observation.set_ranges(requested, served));
    }
}

pub(crate) fn add_resource() {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "observation without an ACTIVE scope is intentionally skipped"
    )]
    let _ = ACTIVE.try_with(|observation| observation.add_resource());
}

pub(crate) fn add_resources(count: usize) {
    if let Ok(count) = u64::try_from(count) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "observation without an ACTIVE scope is intentionally skipped"
        )]
        let _ = ACTIVE.try_with(|observation| observation.add_resources(count));
    }
}

pub(crate) fn add_backend_calls(count: usize) {
    if let Ok(count) = u64::try_from(count) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "observation without an ACTIVE scope is intentionally skipped"
        )]
        let _ =
            ACTIVE.try_with(|observation| add_observation(&observation.backend_call_count, count));
    }
}

pub(crate) fn add_backend_open() {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "observation without an ACTIVE scope is intentionally skipped"
    )]
    let _ = ACTIVE.try_with(|observation| observation.add_backend_open());
}

pub(crate) fn add_backend_call() {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "observation without an ACTIVE scope is intentionally skipped"
    )]
    let _ = ACTIVE.try_with(|observation| observation.add_backend_call());
}

fn add_observation(value: &AtomicU64, count: u64) {
    // Keep saturation and the uncollected sentinel on the MSRV and current stable compilers.
    let mut current = value.load(Ordering::Relaxed);
    loop {
        let next = if current == UNCOLLECTED {
            count
        } else {
            current.saturating_add(count)
        };
        match value.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

fn collected(value: &AtomicU64) -> Option<u64> {
    match value.load(Ordering::Relaxed) {
        UNCOLLECTED => None,
        value => Some(value),
    }
}

fn protocol_failure(status: u16, stream: DavStreamOutcome) -> Option<DavProtocolFailureClass> {
    match stream {
        DavStreamOutcome::Cancelled { .. } | DavStreamOutcome::Failed { .. } => {
            Some(DavProtocolFailureClass::Transport)
        }
        DavStreamOutcome::Completed if status < 400 => None,
        DavStreamOutcome::Completed if status == 405 || status == 501 => {
            Some(DavProtocolFailureClass::Capability)
        }
        DavStreamOutcome::Completed
            if status == 409 || status == 412 || status == 423 || status == 424 =>
        {
            Some(DavProtocolFailureClass::Precondition)
        }
        DavStreamOutcome::Completed if status >= 500 => Some(DavProtocolFailureClass::Backend),
        DavStreamOutcome::Completed => Some(DavProtocolFailureClass::Request),
    }
}

fn response_start(started: bool) -> DavResponseStart {
    if started {
        DavResponseStart::Started
    } else {
        DavResponseStart::NotStarted
    }
}

pub(crate) fn observe_response(
    response: HttpResponse,
    observation: Arc<DavObservation>,
) -> HttpResponse {
    observation
        .status
        .store(response.status().as_u16(), Ordering::Relaxed);
    response
        .map_body(move |_, body| ObservedBody { body, observation })
        .map_into_boxed_body()
}

struct ObservedBody<B> {
    body: B,
    observation: Arc<DavObservation>,
}

impl<B> MessageBody for ObservedBody<B>
where
    B: MessageBody + Unpin,
{
    type Error = B::Error;

    fn size(&self) -> BodySize {
        self.body.size()
    }

    fn poll_next(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<actix_web::web::Bytes, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.body).poll_next(context) {
            Poll::Ready(Some(Ok(bytes))) => {
                this.observation
                    .response_started
                    .store(true, Ordering::Relaxed);
                add_observation(
                    &this.observation.bytes_sent,
                    u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                );
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.observation.publish(DavStreamOutcome::Failed {
                    response_start: response_start(
                        this.observation.response_started.load(Ordering::Relaxed),
                    ),
                });
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.observation.publish(DavStreamOutcome::Completed);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<B> Drop for ObservedBody<B> {
    fn drop(&mut self) {
        this_publish_cancelled(&self.observation);
    }
}

fn this_publish_cancelled(observation: &DavObservation) {
    observation.publish(DavStreamOutcome::Cancelled {
        response_start: response_start(observation.response_started.load(Ordering::Relaxed)),
    });
}
