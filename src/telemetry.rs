//! OpenTelemetry traces over OTLP/gRPC, enabled only by `OTEL_EXPORTER_OTLP_ENDPOINT`.
//!
//! Spans are built with the OpenTelemetry API instead of bridging `tracing`, so that
//! only the attributes listed here can leave the process.

use std::{
    env,
    future::Future,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    extract::{MatchedPath, Request},
    http::Method,
    middleware::Next,
    response::Response,
};
use opentelemetry::{
    global,
    trace::{FutureExt, SpanKind, Status, TraceContextExt, Tracer},
    Context, KeyValue,
};
use opentelemetry_otlp::SpanExporter;
use opentelemetry_sdk::{trace::SdkTracerProvider, Resource};
use tokio::signal::unix::{signal, SignalKind};

const NAME: &str = "release-date-sorter";
const FLUSH_TIMEOUT: Duration = Duration::from_secs(3);

/// Returns `None`, leaving the global tracer a no-op, when no endpoint is configured
/// or the exporter cannot be built. Must be called inside the Tokio runtime.
pub fn init() -> Option<SdkTracerProvider> {
    env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|endpoint| !endpoint.is_empty())?;
    // Endpoint, headers and timeout are read from the environment by the exporter.
    let Ok(exporter) = SpanExporter::builder().with_tonic().build() else {
        // The error is not logged because it may quote the configuration.
        tracing::warn!("OpenTelemetry disabled: invalid exporter configuration");
        return None;
    };
    let mut resource = Resource::builder();
    if env::var_os("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name(NAME);
    }
    let provider = SdkTracerProvider::builder()
        .with_resource(resource.build())
        .with_batch_exporter(exporter)
        .build();
    global::set_tracer_provider(provider.clone());
    Some(provider)
}

/// Sends buffered spans when the process is asked to stop.
///
/// Without a handler, PID 1 (the container case) ignores SIGTERM and SIGINT and keeps
/// serving until SIGKILL, while any other process dies at once. Both are preserved.
pub fn flush_on_signal(provider: SdkTracerProvider) -> std::io::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        loop {
            let kind = tokio::select! {
                _ = terminate.recv() => SignalKind::terminate(),
                _ = interrupt.recv() => SignalKind::interrupt(),
            };
            let flushing = provider.clone();
            let flush = tokio::task::spawn_blocking(move || flushing.force_flush());
            // Spans are lost if the collector does not answer in time.
            let _ = tokio::time::timeout(FLUSH_TIMEOUT, flush).await;
            if std::process::id() != 1 {
                std::process::exit(128 + kind.as_raw_value());
            }
        }
    });
    Ok(())
}

/// One server span per request, named by method and route pattern. The URI, headers
/// and bodies are never read.
pub async fn http_span(request: Request, next: Next) -> Response {
    let method = match *request.method() {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ => "_OTHER",
    };
    let mut attributes = vec![KeyValue::new("http.request.method", method)];
    let mut name = method.to_string();
    // Absent for static files, which are reported by method only.
    if let Some(route) = request.extensions().get::<MatchedPath>() {
        name = format!("{method} {}", route.as_str());
        attributes.push(KeyValue::new("http.route", route.as_str().to_string()));
    }
    let tracer = global::tracer(NAME);
    let span = tracer
        .span_builder(name)
        .with_kind(SpanKind::Server)
        .with_attributes(attributes)
        .start(&tracer);
    let cx = Context::current_with_span(span);

    let response = next.run(request).await;

    let status = response.status();
    let span = cx.span();
    span.set_attribute(KeyValue::new(
        "http.response.status_code",
        i64::from(status.as_u16()),
    ));
    if status.is_server_error() {
        span.set_attribute(KeyValue::new("error.type", status.as_str().to_string()));
        span.set_status(Status::error(""));
    }
    response
}

#[derive(Default)]
struct VolumeCounts {
    scraped: AtomicI64,
    inserted: AtomicI64,
}

/// Records how many volumes the current crawl found on a page.
pub fn count_scraped(count: usize) {
    if let Some(counts) = Context::current().get::<Arc<VolumeCounts>>() {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        counts.scraped.fetch_add(count, Ordering::Relaxed);
    }
}

/// Records one volume newly inserted by the current crawl.
pub fn count_inserted() {
    if let Some(counts) = Context::current().get::<Arc<VolumeCounts>>() {
        counts.inserted.fetch_add(1, Ordering::Relaxed);
    }
}

/// The span of one crawl run, with a child span for each series.
pub struct CrawlRun {
    cx: Context,
    succeeded: i64,
    failed: i64,
    scraped: i64,
    inserted: i64,
}

impl CrawlRun {
    pub fn start() -> Self {
        let span = global::tracer(NAME).start("crawl");
        Self {
            cx: Context::new().with_span(span),
            succeeded: 0,
            failed: 0,
            scraped: 0,
            inserted: 0,
        }
    }

    /// Runs the crawl of one series and returns its result unchanged.
    pub async fn series<T>(
        &mut self,
        id: &'static str,
        crawl: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let tracer = global::tracer(NAME);
        let mut span = tracer.start_with_context("crawl.series", &self.cx);
        opentelemetry::trace::Span::set_attribute(&mut span, KeyValue::new("crawl.series.id", id));
        let counts = Arc::new(VolumeCounts::default());
        let cx = self.cx.with_span(span).with_value(counts.clone());

        let result = crawl.with_context(cx.clone()).await;

        let scraped = counts.scraped.load(Ordering::Relaxed);
        let inserted = counts.inserted.load(Ordering::Relaxed);
        self.scraped += scraped;
        self.inserted += inserted;
        let span = cx.span();
        span.set_attribute(KeyValue::new("crawl.volumes.scraped", scraped));
        span.set_attribute(KeyValue::new("crawl.volumes.inserted", inserted));
        match &result {
            Ok(_) => self.succeeded += 1,
            Err(e) => {
                self.failed += 1;
                span.set_attribute(KeyValue::new("error.type", error_type(e)));
                span.set_status(Status::error(""));
            }
        }
        result
    }

    pub fn finish(self) {
        let span = self.cx.span();
        for (key, value) in [
            ("crawl.series.succeeded", self.succeeded),
            ("crawl.series.failed", self.failed),
            ("crawl.volumes.scraped", self.scraped),
            ("crawl.volumes.inserted", self.inserted),
        ] {
            span.set_attribute(KeyValue::new(key, value));
        }
        if self.failed > 0 {
            span.set_status(Status::error(""));
        }
        span.end();
    }
}

/// The type of the underlying error. Messages are never exported.
fn error_type(error: &anyhow::Error) -> &'static str {
    if error.is::<reqwest::Error>() {
        "reqwest::Error"
    } else if error.is::<sqlx::Error>() {
        "sqlx::Error"
    } else {
        "anyhow::Error"
    }
}
