use std::{ops::Deref, sync::Arc};

use bytes::Bytes;
use reports_core::{
    BoxFuture, ConversionError, ConvertRequest, Converter, HealthReport, PdfOptions, TimeSpan,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    BrowserTransport, Engine, EngineOptions, browser::BrowserInstance, options::Tuning,
    telemetry::Metrics,
};

/// An engine with options that suit tests. The browser runs without its sandbox, because the HTML is
/// trusted and CI machines deny it user namespaces; set `REPORTS_TEST_SANDBOX` to run it with one. Set
/// `REPORTS_TEST_PIPE` to talk to Chrome over a pipe, as the server does by default, instead of a WebSocket.
pub(crate) struct TestEngine(Arc<Engine>);

impl Deref for TestEngine {
    type Target = Arc<Engine>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TestEngine {
    pub(crate) fn new(configure: impl FnOnce(&mut EngineOptions, &mut Tuning)) -> Self {
        Self::with_metrics(Metrics::global(), configure)
    }

    pub(crate) fn with_metrics(
        metrics: Metrics,
        configure: impl FnOnce(&mut EngineOptions, &mut Tuning),
    ) -> Self {
        let mut options = EngineOptions::default();
        options.browser.no_sandbox = std::env::var_os("REPORTS_TEST_SANDBOX").is_none();
        options.browser.disable_dev_shm_usage = true;
        options.browser.startup_timeout = TimeSpan::from_secs(60);
        options.browser.transport = if std::env::var_os("REPORTS_TEST_PIPE").is_some() {
            BrowserTransport::Pipe
        } else {
            BrowserTransport::WebSocket
        };
        let mut tuning = Tuning::default();
        configure(&mut options, &mut tuning);
        // The scripted browsers have an executable of their own, and speak only WebSocket.
        if options.browser.executable_path.is_some() {
            options.browser.transport = BrowserTransport::WebSocket;
        }
        Self(Engine::with_tuning(options, tuning, metrics).unwrap())
    }

    /// Converts a document and collects the PDF.
    pub(crate) async fn convert(
        &self,
        html: &str,
        options: PdfOptions,
    ) -> Result<Vec<u8>, ConversionError> {
        self.convert_until(html, options, CancellationToken::new())
            .await
    }

    pub(crate) async fn convert_until(
        &self,
        html: &str,
        options: PdfOptions,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>, ConversionError> {
        let (conversion, mut chunks) = self.begin(html, options, cancel);
        let collect = async {
            let mut pdf = Vec::new();
            while let Some(chunk) = chunks.recv().await {
                pdf.extend_from_slice(&chunk);
            }
            pdf
        };
        let (result, pdf) = tokio::join!(conversion, collect);
        match result {
            Ok(size) => {
                assert_eq!(size, pdf.len() as u64);
                Ok(pdf)
            }
            Err(error) => {
                assert!(pdf.is_empty(), "a failed conversion wrote {}", pdf.len());
                Err(error)
            }
        }
    }

    /// Converts a document that has to succeed.
    #[track_caller]
    pub(crate) fn pdf(&self, html: &str) -> impl Future<Output = Vec<u8>> {
        self.pdf_with(html, PdfOptions::default())
    }

    #[track_caller]
    pub(crate) fn pdf_with(
        &self,
        html: &str,
        options: PdfOptions,
    ) -> impl Future<Output = Vec<u8>> {
        let caller = std::panic::Location::caller();
        async move {
            match self.convert(html, options).await {
                Ok(pdf) => pdf,
                Err(error) => panic!("{caller}: the conversion failed: {error}"),
            }
        }
    }

    /// The future and the PDF's receiver, for tests that drop either.
    pub(crate) fn begin(
        &self,
        html: &str,
        options: PdfOptions,
        cancel: CancellationToken,
    ) -> (
        BoxFuture<'static, Result<u64, ConversionError>>,
        mpsc::Receiver<Bytes>,
    ) {
        self.begin_for("caller", html, options, cancel)
    }

    pub(crate) fn begin_for(
        &self,
        caller: &str,
        html: &str,
        options: PdfOptions,
        cancel: CancellationToken,
    ) -> (
        BoxFuture<'static, Result<u64, ConversionError>>,
        mpsc::Receiver<Bytes>,
    ) {
        let (sink, chunks) = mpsc::channel(1);
        let request = ConvertRequest {
            html: html.to_owned(),
            options,
            caller: caller.into(),
        };
        let conversion = Converter::convert(self.0.as_ref(), request, sink, cancel);
        (conversion, chunks)
    }

    /// What the engine says of its recent conversions.
    pub(crate) fn conversions(&self) -> String {
        self.tracker().describe()
    }

    /// The report of the health check called `name`.
    pub(crate) async fn health(&self, name: &str) -> HealthReport {
        let checks = self.health_checks();
        let check = checks.iter().find(|check| check.name() == name).unwrap();
        check.check().await
    }

    pub(crate) fn browser(&self) -> Arc<BrowserInstance> {
        self.browsers().current().expect("a browser is running")
    }

    /// Whether nothing is running, waiting, or leased.
    pub(crate) fn is_idle(&self) -> bool {
        self.limiter().active() == 0
            && self.limiter().queued() == 0
            && self.browsers().leases() == 0
    }
}
