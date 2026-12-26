//! `POST /convert`: authenticate, admit, read, convert, stream.

use std::{
    fmt,
    panic::AssertUnwindSafe,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::{
    body::Body,
    extract::{Request, State},
    response::Response,
};
use bytes::Bytes;
use futures_util::FutureExt as _;
use http::{HeaderValue, Method, header, request::Parts};
use http_body::Frame;
use reports_core::{
    ConversionError, ConversionErrorKind, ConvertRequest, Converter, PdfSink,
    problem::{CLIENT_CLOSED_REQUEST, Problem, TraceId},
};
use reports_gateway::TenantLease;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::Instrument as _;

use crate::{
    app::{App, Backend},
    body::Upload,
    connection::ConnectionState,
    ending::Ending,
    intake::Intake,
    problems,
    security::{Denied, Lease, Permission, Refusal},
};

/// PDF chunks between the converter and the socket. The converter waits when the client is slower, so
/// this bounds the memory of a slow download.
const BUFFERED_CHUNKS: usize = 1;

/// The request's places in the limits of the caller and of its tenant.
type Places = (Lease, Option<TenantLease>);

pub(crate) async fn handle(State(app): State<Arc<App>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    if parts.method != Method::POST {
        return problems::respond(problems::method_not_allowed("POST"), &parts);
    }
    // Before authentication, and without an audit line, as ASP.NET Core's routing does it.
    let Some(intake) = Intake::of(&parts.headers) else {
        return problems::respond(Problem::new(415), &parts);
    };

    let trace = problems::trace_id(&parts.extensions, &parts.headers);
    parts.extensions.insert(trace.clone());
    let mut audit = Audit::start(trace);
    match convert(&app, &parts, body, intake, &mut audit).await {
        Ok(started) => started.into_response(audit),
        Err(problem) => {
            audit.status = Some(problem.status);
            problems::respond(problem, &parts)
        }
    }
}

/// Everything before the first PDF byte.
async fn convert(
    app: &App,
    parts: &Parts,
    body: Body,
    intake: Intake,
    audit: &mut Audit,
) -> Result<Started<Places>, Problem> {
    let caller = app
        .security
        .authorize(&parts.headers, Permission::Convert)
        .await
        .map_err(|denied| {
            if let Denied::Forbidden(caller) = &denied {
                audit.caller = Arc::clone(&caller.id);
            }
            app.security.problem(&denied)
        })?;
    audit.caller = Arc::clone(&caller.id);
    let (limits, lease) = app.security.admit(&caller).map_err(|refusal| {
        if let Some(telemetry) = &app.telemetry {
            telemetry.rejected(refusal);
        }
        busy(refusal)
    })?;
    // Authentication took its share.
    let deadline = audit.started + limits.request_timeout;

    let connection = parts
        .extensions
        .get::<Arc<ConnectionState>>()
        .cloned()
        .unwrap_or_default();
    let body_limit = app
        .limits
        .max_request_body_size
        .map_or(limits.max_request_body_bytes, |limit| {
            limit.min(limits.max_request_body_bytes)
        });
    let upload = Upload::new(
        body,
        body_limit,
        app.limits.min_request_body_data_rate,
        Arc::clone(&connection),
    )?;

    // Nothing here outlives the deadline, and dropping it undoes it.
    let prepare = async {
        let (converter, tenant): (Arc<dyn Converter>, _) = match &app.backend {
            Backend::Engine(engine) => (Arc::clone(engine), None),
            Backend::Gateway(gateway) => {
                let (converter, lease) = gateway.admit(&caller, &parts.headers).await?;
                (Arc::new(converter), Some(lease))
            }
        };
        let document = intake.read(upload).await?;
        Ok::<_, Problem>((converter, tenant, document))
    };
    let (converter, tenant, document) = tokio::time::timeout_at(deadline, prepare)
        .await
        .map_err(|_| problems::late())??;
    let request = ConvertRequest {
        html: document.html,
        options: document.options,
        caller: caller.partition,
    };
    start(
        |sink, cancel| converter.convert(request, sink, cancel),
        (lease, tenant),
        deadline,
        connection,
    )
    .await
    .map_err(Failure::into_problem)
}

/// Runs the conversion as a task of its own and waits for the first chunk. `places` are held until
/// the client has the response, or the conversion failed; `deadline` covers the same time.
async fn start<P: Send + Unpin + 'static, F>(
    conversion: impl FnOnce(PdfSink, CancellationToken) -> F,
    places: P,
    deadline: Instant,
    connection: Arc<ConnectionState>,
) -> Result<Started<P>, Failure>
where
    F: Future<Output = Result<u64, ConversionError>> + Send + 'static,
{
    let (sink, mut chunks) = mpsc::channel(BUFFERED_CHUNKS);
    let (sender, mut outcome) = oneshot::channel();
    let cancel = CancellationToken::new();
    let conversion = AssertUnwindSafe(conversion(sink, cancel.clone())).catch_unwind();
    let ending = Arc::new(Ending::new(Arc::clone(&connection)));
    let task = {
        let (cancel, ending) = (cancel.clone(), Arc::clone(&ending));
        async move {
            let (mut conversion, mut deadline) = (pin!(conversion), pin!(sleep_until(deadline)));
            let ended = tokio::select! {
                ended = conversion.as_mut() => Some(ended),
                () = deadline.as_mut() => None,
            };
            let failure = match ended {
                Some(Ok(Ok(_))) => {
                    let _ = sender.send(Ok(places));
                    // hyper does not ask the body for more while the client is not reading, so the
                    // body cannot watch the deadline itself. Its end cancels the token.
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => {}
                        () = deadline => drop(ending.fail()),
                    }
                    return;
                }
                Some(Ok(Err(error))) => Failure::Conversion(error),
                Some(Err(_)) => Failure::Panic,
                None => Failure::Deadline,
            };
            let late = matches!(failure, Failure::Deadline);
            // Before the client can learn that its request is over and send the next one.
            drop(places);
            if ending.fail() {
                failure.log_after_start();
            }
            let _ = sender.send(Err(failure));
            if late {
                // The client has its answer. The conversion holds a page until it has unwound, which a
                // browser that hangs draws out.
                cancel.cancel();
                if conversion.await.is_err() {
                    Failure::Panic.log_after_start();
                }
            }
        }
    };
    tokio::spawn(task.in_current_span());
    let cancel = cancel.drop_guard();

    // A conversion that is late has an outcome while it still holds the other end of `chunks`.
    let (first, over) = tokio::select! {
        biased;
        first = chunks.recv() => (first, None),
        over = &mut outcome => (None, Some(over)),
    };
    let rest = if first.is_some() && ending.start() {
        Rest::Converting(outcome)
    } else {
        let over = match over {
            Some(over) => over,
            None => outcome.await,
        };
        let places = over.unwrap_or(Err(Failure::Panic))?;
        if !ending.start() {
            return Err(Failure::Deadline);
        }
        Rest::Converted(places)
    };
    Ok(Started {
        first,
        chunks,
        rest,
        cancel,
        ending,
        connection,
    })
}

#[derive(Debug)]
enum Failure {
    Conversion(ConversionError),
    Deadline,
    Panic,
}

impl Failure {
    fn into_problem(self) -> Problem {
        match self {
            Self::Conversion(error) => Problem::from(&error),
            Self::Deadline => problems::late(),
            Self::Panic => {
                tracing::error!(
                    target: "Microsoft.AspNetCore.Diagnostics.ExceptionHandlerMiddleware",
                    event_id = 1,
                    "An unhandled exception has occurred while executing the request."
                );
                problems::internal_error()
            }
        }
    }

    fn log_after_start(&self) {
        match self {
            Self::Conversion(error) => tracing::warn!(
                target: "Atli.Reports.Server.Convert",
                event_id = 1,
                "The conversion failed ({}) after the PDF response started; aborting the connection.",
                error.kind
            ),
            Self::Panic => tracing::error!(
                target: "Microsoft.AspNetCore.Server.Kestrel",
                event_id = 13,
                "An unhandled exception was thrown by the application after the PDF response started."
            ),
            Self::Deadline => {}
        }
    }
}

fn busy(refusal: Refusal) -> Problem {
    let status = match refusal {
        Refusal::CallerBusy => 429,
        Refusal::ServerBusy => 503,
    };
    Problem::new(status)
        .title("Conversion capacity is exhausted.")
        .detail("The in-flight request limit was reached. Retry later.")
        .kind(ConversionErrorKind::Busy)
        .retry_after(1)
}

/// What is left of a conversion whose response has started.
enum Rest<P> {
    Converting(oneshot::Receiver<Result<P, Failure>>),
    /// The request keeps its places until the end of the response.
    Converted(P),
    Over,
}

/// A conversion that produced its first chunk, or finished without one.
struct Started<P> {
    first: Option<Bytes>,
    chunks: mpsc::Receiver<Bytes>,
    rest: Rest<P>,
    cancel: DropGuard,
    ending: Arc<Ending>,
    connection: Arc<ConnectionState>,
}

impl<P: Send + Unpin + 'static> Started<P> {
    fn into_response(self, audit: Audit) -> Response {
        self.connection.start_streaming();
        let mut response = Response::new(Body::new(PdfBody {
            first: self.first,
            chunks: self.chunks,
            rest: self.rest,
            _cancel: self.cancel,
            ending: self.ending,
            connection: self.connection,
            audit,
        }));
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/pdf"),
        );
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static(
                "attachment; filename=output.pdf; filename*=UTF-8''output.pdf",
            ),
        );
        response
    }
}

/// The PDF as it arrives. It ends only when the conversion succeeded; otherwise the connection is
/// aborted, so the client never sees a complete response.
struct PdfBody<P> {
    first: Option<Bytes>,
    chunks: mpsc::Receiver<Bytes>,
    rest: Rest<P>,
    /// A client that leaves cancels its conversion. The end of the response stops the deadline.
    _cancel: DropGuard,
    ending: Arc<Ending>,
    connection: Arc<ConnectionState>,
    audit: Audit,
}

impl<P: Unpin> http_body::Body for PdfBody<P> {
    type Data = Bytes;
    type Error = Aborted;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Aborted>>> {
        let this = &mut *self;
        let chunk = match this.first.take() {
            Some(chunk) => Some(chunk),
            None => ready!(this.chunks.poll_recv(cx)),
        };
        if let Some(chunk) = chunk {
            this.connection.sending(chunk.len());
            return Poll::Ready(Some(Ok(Frame::data(chunk))));
        }
        if let Rest::Converting(outcome) = &mut this.rest {
            let Ok(Ok(places)) = ready!(outcome.poll_unpin(cx)) else {
                this.rest = Rest::Over;
                // The task has done so, unless it is gone.
                this.ending.fail();
                return Poll::Ready(Some(Err(Aborted)));
            };
            this.rest = Rest::Converted(places);
        }
        ready!(this.connection.poll_sent(cx));
        if !this.ending.complete() {
            return Poll::Ready(Some(Err(Aborted)));
        }
        // Before the client can learn that its request is over and send the next one.
        this.rest = Rest::Over;
        this.audit.status = Some(200);
        Poll::Ready(None)
    }
}

impl<P> Drop for PdfBody<P> {
    fn drop(&mut self) {
        // The status went out before the connection was aborted. Otherwise the client left.
        if self.ending.is_broken_off() {
            self.audit.status = Some(200);
        }
        self.connection.request_finished();
    }
}

#[derive(Debug)]
struct Aborted;

impl fmt::Display for Aborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the conversion failed after the response started")
    }
}

impl std::error::Error for Aborted {}

/// The log line of a conversion request, written when it is over: who, how it ended, how long. It
/// leaves out HTML, URLs, credentials, error messages, and anything else about the document.
struct Audit {
    /// What a problem's `traceId` says too, so that one leads to the other.
    trace: TraceId,
    caller: Arc<str>,
    started: Instant,
    /// `None` until the response is complete; a request dropped before that was abandoned.
    status: Option<u16>,
}

impl Audit {
    fn start(trace: TraceId) -> Self {
        Self {
            trace,
            caller: Arc::from("anonymous"),
            started: Instant::now(),
            status: None,
        }
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        tracing::info!(
            target: "Atli.Reports.Server",
            event_id = 20,
            "Reports conversion caller {} completed with status {} in {} ms. Trace {}.",
            self.caller,
            self.status.unwrap_or(CLIENT_CLOSED_REQUEST),
            Milliseconds(self.started.elapsed()),
            self.trace.0,
        );
    }
}

/// A duration as .NET prints `TotalMilliseconds`, in 100 ns steps.
pub(crate) struct Milliseconds(pub Duration);

impl fmt::Display for Milliseconds {
    #[expect(clippy::cast_precision_loss, reason = "exact up to 28 years")]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", (self.0.as_nanos() / 100) as f64 / 10_000.0)
    }
}
