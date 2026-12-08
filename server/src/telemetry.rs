//! Logging and OpenTelemetry tracing.
//!
//! Traces are only exported when `OTEL_EXPORTER_OTLP_ENDPOINT` (or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) is set: OTLP over HTTP/protobuf,
//! batched, sampler ParentBased(AlwaysOn), W3C `traceparent` in and out.
//! Without the variable no exporter, no propagator and no OpenTelemetry layer
//! is installed; the server sends nothing and logs as before.
//!
//! What becomes a span: each incoming request ([`http_span`], named after
//! the route template, never the raw path or query), each upstream call
//! ([`send`], attribute `witterung.source`, no URL: Pirate Weather has its
//! key in the path), each database access ([`crate::App::blocking`]) and
//! each background run (poll round, radar prefetch) as its own root span.
//! No coordinates, bodies, tokens or query strings go into attributes.
//!
//! Logs: text as before, or JSON (one object per line, with `trace_id` and
//! `span_id` inside a span) with `WITTERUNG_LOG_FORMAT=json`. Without the
//! variable JSON is the default exactly when traces are exported, so the
//! log lines link to their traces in Grafana.

use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use axum::extract::{MatchedPath, Request};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::propagation::{Extractor, Injector};
use opentelemetry::trace::{Status, TraceContextExt, TracerProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use opentelemetry_sdk::Resource;
use tracing::field::Empty;
use tracing::{Dispatch, Instrument, Level, Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::format::{Format, Json, JsonFields, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

/// Service name when `OTEL_SERVICE_NAME` is not set.
pub const DEFAULT_SERVICE_NAME: &str = "witterung";

/// Keeps the exporter alive; [`Telemetry::shutdown`] flushes it.
pub struct Telemetry {
    provider: Option<SdkTracerProvider>,
}

impl Telemetry {
    /// Whether traces are exported.
    pub fn exporting(&self) -> bool {
        self.provider.is_some()
    }

    /// Sends the spans still in the batch (at most 5 s).
    pub async fn shutdown(self) {
        if let Some(provider) = self.provider {
            // The exporter uses a blocking HTTP client: not on a runtime thread.
            let result = tokio::task::spawn_blocking(move || {
                provider.shutdown_with_timeout(Duration::from_secs(5))
            })
            .await;
            if let Ok(Err(e)) = result {
                eprintln!("OpenTelemetry: Export beim Beenden fehlgeschlagen: {e}");
            }
        }
    }
}

/// Reads a variable, empty counts as unset.
fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Whether an OTLP endpoint is configured (`lookup` reads a variable).
pub fn otlp_configured(lookup: impl Fn(&str) -> Option<String>) -> bool {
    [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    ]
    .iter()
    .any(|name| lookup(name).is_some_and(|v| !v.trim().is_empty()))
}

/// `OTEL_SERVICE_NAME` or [`DEFAULT_SERVICE_NAME`].
pub fn service_name(lookup: impl Fn(&str) -> Option<String>) -> String {
    lookup("OTEL_SERVICE_NAME")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_owned())
}

/// JSON logs: `WITTERUNG_LOG_FORMAT=json|text`, otherwise JSON when exporting.
pub fn json_logs(lookup: impl Fn(&str) -> Option<String>, exporting: bool) -> bool {
    match lookup("WITTERUNG_LOG_FORMAT").map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "json" => true,
        Some(v) if v == "text" => false,
        _ => exporting,
    }
}

/// The tracer provider, `None` without an OTLP endpoint (nothing is started).
pub fn tracer_provider(
    lookup: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<SdkTracerProvider>> {
    if !otlp_configured(&lookup) {
        return Ok(None);
    }
    // Endpoint, headers and timeout come from the OTEL_EXPORTER_OTLP_* variables.
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()?;
    let resource = Resource::builder()
        .with_service_name(service_name(&lookup))
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build();
    Ok(Some(
        SdkTracerProvider::builder()
            .with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOn)))
            .with_batch_exporter(exporter)
            .with_resource(resource)
            .build(),
    ))
}

/// The dispatcher, for the trace IDs in JSON log lines (inside an event
/// the current dispatcher is not reachable through `tracing`).
static DISPATCH: OnceLock<Dispatch> = OnceLock::new();

/// Installs logging and, with an OTLP endpoint, tracing. `RUST_LOG`
/// filters the logs only, not the spans.
pub fn init() -> Telemetry {
    let provider = match tracer_provider(env) {
        Ok(p) => p,
        Err(e) => {
            // Without traces, but the server still runs.
            eprintln!("OpenTelemetry nicht eingerichtet: {e}");
            None
        }
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // Spans stay out of the log lines (as before); IDs come from JsonWithTrace.
    let no_spans = filter_fn(|m| !m.is_span());
    let fmt = if json_logs(env, provider.is_some()) {
        tracing_subscriber::fmt::layer()
            .fmt_fields(JsonFields::new())
            .event_format(JsonWithTrace(
                tracing_subscriber::fmt::format()
                    .json()
                    .flatten_event(true)
                    .with_current_span(false)
                    .with_span_list(false),
            ))
            .with_filter(filter)
            .with_filter(no_spans)
            .boxed()
    } else {
        // No colour codes: Loki reads the level from the plain text.
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_filter(filter)
            .with_filter(no_spans)
            .boxed()
    };
    let otel = provider.as_ref().map(|p| {
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        opentelemetry::global::set_tracer_provider(p.clone());
        tracing_opentelemetry::layer()
            .with_tracer(p.tracer("witterung"))
            .with_location(false)
            .with_target(false)
            // Our spans; as span events only warnings and errors (info
            // lines can name places, they stay in the logs).
            .with_filter(filter_fn(|m| {
                if m.is_span() {
                    m.target().starts_with("witterung")
                } else {
                    *m.level() <= Level::WARN
                }
            }))
    });
    tracing_subscriber::registry().with(fmt).with(otel).init();
    tracing::dispatcher::get_default(|d| {
        let _ = DISPATCH.set(d.clone());
    });
    Telemetry { provider }
}

/// Wraps the JSON format: `"trace_id"` and `"span_id"` first in each line
/// written inside a sampled span.
struct JsonWithTrace(Format<Json>);

impl<S, N> FormatEvent<S, N> for JsonWithTrace
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> fmt::Result {
        let mut line = String::new();
        self.0.format_event(ctx, Writer::new(&mut line), event)?;
        let span = event
            .parent()
            .cloned()
            .or_else(|| ctx.current_span().id().cloned());
        let ids = span.and_then(|id| {
            let cx = tracing_opentelemetry::get_otel_context(&id, DISPATCH.get()?)?;
            let sc = cx.span().span_context().clone();
            sc.is_valid().then(|| (sc.trace_id(), sc.span_id()))
        });
        match (ids, line.strip_prefix('{')) {
            (Some((trace, span)), Some(rest)) => {
                write!(
                    writer,
                    "{{\"trace_id\":\"{trace}\",\"span_id\":\"{span}\",{rest}"
                )
            }
            _ => writer.write_str(&line),
        }
    }
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

struct HeaderInjector<'a>(&'a mut HeaderMap);

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(key.as_bytes()),
            axum::http::HeaderValue::from_str(&value),
        ) {
            self.0.insert(name, value);
        }
    }
}

/// Marks `span` as failed: status `error` plus an `exception` event.
/// `message` must not contain URLs or secrets.
pub fn record_error(span: &Span, message: &str) {
    span.record("otel.status_code", "error");
    span.set_status(Status::error(message.to_owned()));
    span.add_event(
        "exception",
        vec![KeyValue::new("exception.message", message.to_owned())],
    );
}

/// Middleware: one server span per request, child of an incoming
/// `traceparent`, named `METHOD /route/{template}`. 5xx sets status `error`.
/// The Docker healthcheck (`/health` without `traceparent`) gets no span.
pub async fn http_span(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let headers = request.headers();
    if route.as_deref() == Some("/health") && !headers.contains_key("traceparent") {
        return next.run(request).await;
    }
    let method = request.method().as_str().to_owned();
    let name = match &route {
        Some(r) => format!("{method} {r}"),
        None => method.clone(),
    };
    let span = tracing::info_span!(
        "http.server",
        otel.name = %name,
        otel.kind = "server",
        http.request.method = %method,
        http.route = route.as_deref(),
        http.response.status_code = Empty,
        otel.status_code = Empty,
    );
    let parent =
        opentelemetry::global::get_text_map_propagator(|p| p.extract(&HeaderExtractor(headers)));
    let _ = span.set_parent(parent);
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        record_error(&span, &format!("HTTP {}", status.as_u16()));
    }
    response
}

/// Sends `request` inside a client span (`witterung.source` = `source`,
/// e.g. `open_meteo`) and passes the trace context on. The span holds the
/// host but not the URL (keys and coordinates); 4xx/5xx and transport
/// errors set status `error`.
pub async fn send(
    request: reqwest::RequestBuilder,
    source: &'static str,
) -> reqwest::Result<reqwest::Response> {
    let (client, request) = request.build_split();
    let mut request = request?;
    let method = request.method().as_str().to_owned();
    let span = tracing::info_span!(
        "http.client",
        otel.name = %format!("{method} {source}"),
        otel.kind = "client",
        http.request.method = %method,
        server.address = request.url().host_str().unwrap_or_default(),
        witterung.source = source,
        http.response.status_code = Empty,
        error.type = Empty,
        otel.status_code = Empty,
    );
    let cx = span.context();
    opentelemetry::global::get_text_map_propagator(|p| {
        p.inject_context(&cx, &mut HeaderInjector(request.headers_mut()))
    });
    let result = client.execute(request).instrument(span.clone()).await;
    match &result {
        Ok(response) => {
            let status = response.status();
            span.record("http.response.status_code", status.as_u16());
            if status.is_client_error() || status.is_server_error() {
                span.record("error.type", status.as_str());
                record_error(&span, &format!("HTTP {}", status.as_u16()));
            }
        }
        Err(e) => {
            let kind = error_kind(e);
            span.record("error.type", kind);
            record_error(&span, kind);
        }
    }
    result
}

/// Error class without the URL (it can hold keys).
fn error_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_request() {
        "request"
    } else if e.is_body() || e.is_decode() {
        "body"
    } else {
        "transport"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn without_endpoint_nothing_is_started() {
        assert!(tracer_provider(vars(&[])).unwrap().is_none());
        assert!(
            tracer_provider(vars(&[("OTEL_EXPORTER_OTLP_ENDPOINT", " ")]))
                .unwrap()
                .is_none()
        );
        assert!(tracer_provider(vars(&[("OTEL_SERVICE_NAME", "x")]))
            .unwrap()
            .is_none());
    }

    #[test]
    fn endpoint_switches_export_on() {
        assert!(otlp_configured(vars(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://otel-gateway:4318"
        )])));
        assert!(otlp_configured(vars(&[(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://otel-gateway:4318/v1/traces"
        )])));
    }

    #[test]
    fn service_name_defaults_to_witterung() {
        assert_eq!(service_name(vars(&[])), "witterung");
        assert_eq!(
            service_name(vars(&[("OTEL_SERVICE_NAME", "")])),
            "witterung"
        );
        assert_eq!(
            service_name(vars(&[("OTEL_SERVICE_NAME", "wetter")])),
            "wetter"
        );
    }

    #[test]
    fn json_logs_follow_export_unless_set() {
        assert!(!json_logs(vars(&[]), false));
        assert!(json_logs(vars(&[]), true));
        assert!(json_logs(vars(&[("WITTERUNG_LOG_FORMAT", "json")]), false));
        assert!(!json_logs(vars(&[("WITTERUNG_LOG_FORMAT", "text")]), true));
    }
}
