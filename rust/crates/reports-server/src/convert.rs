//! `POST /convert`: authenticate, admit, read, convert, stream.

use std::{
    borrow::Cow,
    fmt,
    panic::AssertUnwindSafe,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
use http::{HeaderValue, Method, StatusCode, header, request::Parts};
use http_body::{Body as _, Frame};
use reports_core::{
    ConversionError, ConversionErrorKind, ConvertRequest,
    problem::{CLIENT_CLOSED_REQUEST, Problem, TraceId},
};
use serde_json::json;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, Sleep},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::Instrument as _;

use crate::{
    app::App,
    body::{self, ContentType, ReadError},
    connection::ConnectionState,
    options, problems,
    request::{self, ConvertBody},
    security::{Denied, Permission, Refusal},
};

/// PDF chunks between the converter and the socket. The converter waits when the client is slower, so
/// this bounds the memory of a slow download.
const BUFFERED_CHUNKS: usize = 1;

pub(crate) async fn handle(State(app): State<Arc<App>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    if parts.method != Method::POST {
        return App::method_not_allowed(&parts, "POST");
    }
    // Before authentication, and without an audit line, as ASP.NET Core's routing does it.
    let content_type = ContentType::of(&parts.headers);
    if content_type == ContentType::Other {
        let trace = problems::trace_id(&parts.extensions, &parts.headers);
        return problems::respond(Problem::new(415), &trace);
    }

    let mut audit = Audit::start();
    let result = respond(&app, &mut parts, body, content_type, &mut audit).await;
    match result {
        Ok(response) => response(audit),
        Err(response) => {
            audit.status = Some(response.status().as_u16());
            response
        }
    }
}

/// Everything before the first PDF byte. `Err` is a finished response.
async fn respond(
    app: &App,
    parts: &mut Parts,
    body: Body,
    content_type: ContentType,
    audit: &mut Audit,
) -> Result<impl FnOnce(Audit) -> Response + use<>, Response> {
    let caller = match app
        .security
        .authorize(&parts.headers, Permission::Convert)
        .await
    {
        Ok(caller) => caller,
        Err(denied) => {
            if let Denied::Forbidden(caller) = &denied {
                audit.caller = Arc::clone(&caller.id);
            }
            return Err(app.denied(&denied, parts));
        }
    };
    audit.caller = Arc::clone(&caller.id);
    let (limits, lease) = app.security.admit(&caller).map_err(|refusal| {
        if let Some(telemetry) = &app.telemetry {
            telemetry.rejected(refusal);
        }
        busy(
            refusal,
            &problems::trace_id(&parts.extensions, &parts.headers),
        )
    })?;
    let deadline = Instant::now() + limits.request_timeout;

    let body_limit = app
        .limits
        .max_request_body_size
        .map_or(limits.max_request_body_bytes, |limit| {
            limit.min(limits.max_request_body_bytes)
        });
    if body.size_hint().lower() > body_limit {
        return Err(problem(413, parts));
    }

    // Nothing here outlives the deadline, and dropping it undoes it.
    let prepare = async {
        let tenant = match &app.gateway {
            None => None,
            Some(gateway) => {
                let trace = problems::trace_id(&parts.extensions, &parts.headers);
                parts.extensions.insert(trace);
                parts.extensions.insert(caller);
                Some(
                    gateway
                        .admit(parts)
                        .await
                        .map_err(|response| response.map(Body::from))?,
                )
            }
        };
        let request = read_request(app, parts, body, content_type, body_limit).await?;
        Ok::<_, Response>((tenant, request))
    };
    let prepared = tokio::time::timeout_at(deadline, prepare).await;
    let (tenant, request) = match prepared {
        Ok(prepared) => prepared?,
        Err(_) => {
            return Err(problems::conversion(
                &deadline_error(),
                &problems::trace_id(&parts.extensions, &parts.headers),
            ));
        }
    };
    let started = convert(app, parts, request, (lease, tenant), deadline).await?;
    Ok(|audit| started.into_response(audit))
}

async fn read_request(
    app: &App,
    parts: &Parts,
    body: Body,
    content_type: ContentType,
    limit: u64,
) -> Result<ConvertRequest, Response> {
    if body.is_end_stream() {
        return Err(problem(400, parts));
    }
    let ContentType::Json(charset) = content_type else {
        return Err(problem(415, parts));
    };
    let bytes = body::read(body, limit, app.limits.min_request_body_data_rate)
        .await
        .map_err(|error| match error {
            ReadError::TooLarge => problem(413, parts),
            ReadError::TooSlow => problem(408, parts),
            ReadError::Malformed => problem(400, parts),
            ReadError::Disconnected => {
                let mut response = Response::new(Body::empty());
                *response.status_mut() = client_closed_request();
                response
            }
        })?;
    if let Some(connection) = parts.extensions.get::<Arc<ConnectionState>>() {
        connection.body_read();
    }
    let json: Cow<'_, [u8]> = charset.to_utf8(&bytes).ok_or_else(|| problem(415, parts))?;
    let trace = || problems::trace_id(&parts.extensions, &parts.headers);
    let request = request::parse(&json).map_err(|error| {
        problems::respond(
            Problem::new(400)
                .title("One or more validation errors occurred.")
                .errors(json!({ (error.path): [error.message] })),
            &trace(),
        )
    })?;
    let ConvertBody { html, options } = request.ok_or_else(|| problem(400, parts))?;
    let invalid = |message: String| {
        problems::conversion(
            &ConversionError::new(ConversionErrorKind::InvalidRequest, message),
            &trace(),
        )
    };
    let html = html
        .filter(|html| !html.trim_start().is_empty())
        .ok_or_else(|| invalid("HTML content is required.".into()))?;
    let options = options::map(options).map_err(invalid)?;
    Ok(ConvertRequest { html, options })
}

/// Runs the conversion as a task of its own and waits for the first chunk. `leases` are held until
/// the client has the response, or the conversion failed; `deadline` covers the same time.
async fn convert<L: Send + Unpin + 'static>(
    app: &App,
    parts: &mut Parts,
    request: ConvertRequest,
    leases: L,
    deadline: Instant,
) -> Result<Started<L>, Response> {
    let connection = parts
        .extensions
        .remove::<Arc<ConnectionState>>()
        .unwrap_or_default();
    let trace_source = parts.extensions.get::<TraceId>().cloned();
    let context = std::mem::take(&mut parts.extensions);
    if let Some(trace) = trace_source {
        parts.extensions.insert(trace);
    }

    let (sink, mut chunks) = mpsc::channel(BUFFERED_CHUNKS);
    let (sender, mut outcome) = oneshot::channel();
    let cancel = CancellationToken::new();
    let conversion = app
        .converter
        .convert(request, context, sink, cancel.clone());
    // Whether this request's response has started. Sequentially consistent, so that a failure at the
    // same moment is seen by one side at least.
    let streaming = Arc::new(AtomicBool::new(false));
    let task = {
        let (cancel, connection) = (cancel.clone(), Arc::clone(&connection));
        let streaming = Arc::clone(&streaming);
        async move {
            let mut deadline = pin!(tokio::time::sleep_until(deadline));
            let result = AssertUnwindSafe(run(conversion, &cancel, deadline.as_mut()))
                .catch_unwind()
                .await
                .unwrap_or(Err(Failure::Panic));
            let (result, failure) = match result {
                Ok(()) => (Ok(leases), None),
                Err(failure) => {
                    // Before the client can learn that its request is over and send the next one.
                    drop(leases);
                    (Err(failure.clone()), Some(failure))
                }
            };
            let _ = sender.send(result);
            match failure {
                Some(failure) if streaming.load(Ordering::SeqCst) => {
                    failure.log_after_start();
                    connection.abort();
                }
                Some(_) => {}
                // hyper does not ask the body for more while the client is not reading, so the body
                // cannot watch the deadline itself. Its end cancels the token.
                None => tokio::select! {
                    biased;
                    () = cancel.cancelled() => {}
                    () = deadline => connection.abort(),
                },
            }
        }
    };
    tokio::spawn(task.in_current_span());
    let cancel = cancel.drop_guard();

    let first = chunks.recv().await;
    let mut result = if first.is_some() {
        streaming.store(true, Ordering::SeqCst);
        // The task may have failed before it could see that the response starts.
        outcome.try_recv().ok()
    } else {
        Some((&mut outcome).await.unwrap_or(Err(Failure::Panic)))
    };
    if let Some(Err(failure)) = result {
        streaming.store(false, Ordering::SeqCst);
        let trace = problems::trace_id(&parts.extensions, &parts.headers);
        return Err(match failure {
            Failure::Conversion(error) => problems::conversion(&error, &trace),
            Failure::Deadline => problems::conversion(&deadline_error(), &trace),
            Failure::Panic => {
                tracing::error!(
                    target: "Microsoft.AspNetCore.Diagnostics.ExceptionHandlerMiddleware",
                    event_id = 1,
                    "An unhandled exception has occurred while executing the request."
                );
                problems::internal_error(&trace)
            }
        });
    }
    Ok(Started {
        first,
        chunks,
        outcome: result.is_none().then_some(outcome),
        leases: result.take().and_then(Result::ok),
        cancel,
        connection,
    })
}

/// The conversion within the deadline. At the deadline it is cancelled, and still awaited: it
/// holds a page until it has unwound.
async fn run(
    conversion: impl Future<Output = Result<u64, ConversionError>>,
    cancel: &CancellationToken,
    deadline: Pin<&mut Sleep>,
) -> Result<(), Failure> {
    let mut conversion = pin!(conversion);
    tokio::select! {
        result = conversion.as_mut() => result.map(drop).map_err(Failure::Conversion),
        () = deadline => {
            cancel.cancel();
            let _ = conversion.await;
            Err(Failure::Deadline)
        }
    }
}

#[derive(Debug, Clone)]
enum Failure {
    Conversion(ConversionError),
    Deadline,
    Panic,
}

impl Failure {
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

fn deadline_error() -> ConversionError {
    ConversionError::new(
        ConversionErrorKind::Timeout,
        "The request exceeded the caller's time limit.",
    )
}

fn problem(status: u16, parts: &Parts) -> Response {
    let trace = problems::trace_id(&parts.extensions, &parts.headers);
    problems::respond(Problem::new(status), &trace)
}

fn busy(refusal: Refusal, trace: &TraceId) -> Response {
    let status = match refusal {
        Refusal::CallerBusy => 429,
        Refusal::ServerBusy => 503,
    };
    let problem = Problem::new(status)
        .title("Conversion capacity is exhausted.")
        .detail("The in-flight request limit was reached. Retry later.")
        .kind(ConversionErrorKind::Busy)
        .retry_after(1);
    problems::respond(problem, trace)
}

fn client_closed_request() -> StatusCode {
    StatusCode::from_u16(CLIENT_CLOSED_REQUEST).unwrap_or(StatusCode::BAD_REQUEST)
}

/// A conversion that produced its first chunk, or finished without one.
struct Started<L> {
    first: Option<Bytes>,
    chunks: mpsc::Receiver<Bytes>,
    /// `None` once it has arrived, which is a success.
    outcome: Option<oneshot::Receiver<Result<L, Failure>>>,
    leases: Option<L>,
    cancel: DropGuard,
    connection: Arc<ConnectionState>,
}

impl<L: Send + Unpin + 'static> Started<L> {
    fn into_response(self, audit: Audit) -> Response {
        self.connection.start_streaming();
        let mut response = Response::new(Body::new(PdfBody {
            first: self.first,
            chunks: self.chunks,
            outcome: self.outcome,
            leases: self.leases,
            _cancel: self.cancel,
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
struct PdfBody<L> {
    first: Option<Bytes>,
    chunks: mpsc::Receiver<Bytes>,
    outcome: Option<oneshot::Receiver<Result<L, Failure>>>,
    /// The request's place in the limits, from the end of the conversion to the end of the response.
    leases: Option<L>,
    /// A client that leaves cancels its conversion. The end of the response stops the deadline.
    _cancel: DropGuard,
    connection: Arc<ConnectionState>,
    audit: Audit,
}

impl<L: Unpin> http_body::Body for PdfBody<L> {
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
        if let Some(outcome) = &mut this.outcome {
            let outcome = ready!(outcome.poll_unpin(cx));
            this.outcome = None;
            let Ok(Ok(leases)) = outcome else {
                this.connection.abort();
                return Poll::Ready(Some(Err(Aborted)));
            };
            this.leases = Some(leases);
        }
        ready!(this.connection.poll_sent(cx));
        // Before the client can learn that its request is over and send the next one.
        this.leases = None;
        this.audit.status = Some(200);
        Poll::Ready(None)
    }
}

impl<L> Drop for PdfBody<L> {
    fn drop(&mut self) {
        // The status went out before the connection was aborted. Otherwise the client left.
        if self.connection.is_aborted() {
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
    caller: Arc<str>,
    started: Instant,
    /// `None` until the response is complete; a request dropped before that was abandoned.
    status: Option<u16>,
}

impl Audit {
    fn start() -> Self {
        Self {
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
            "Reports conversion caller {} completed with status {} in {} ms.",
            self.caller,
            self.status.unwrap_or(CLIENT_CLOSED_REQUEST),
            Milliseconds(self.started.elapsed()),
        );
    }
}

/// A duration as .NET prints `TotalMilliseconds`, in 100 ns steps.
pub(crate) struct Milliseconds(pub Duration);

impl fmt::Display for Milliseconds {
    #[allow(clippy::cast_precision_loss)] // Exact up to 28 years.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", (self.0.as_nanos() / 100) as f64 / 10_000.0)
    }
}
