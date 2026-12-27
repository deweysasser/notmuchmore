//! OTLP/HTTP (protobuf) export through the OpenTelemetry SDK.
//!
//! The exporter also honors the standard `OTEL_EXPORTER_OTLP_*` variables (headers,
//! timeout, compression), the reader `OTEL_METRIC_EXPORT_INTERVAL` (default 60s), and the
//! resource `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES`. Close flushes, so short
//! runs still export.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter, MeterProvider as _};
use opentelemetry::{InstrumentationScope, KeyValue};
use opentelemetry_otlp::{MetricExporter, WithExportConfig as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;

use super::{Sink, Tag, join};

pub(super) struct Otlp {
    prefix: String,
    provider: SdkMeterProvider,
    meter: Meter,
    counters: Mutex<HashMap<String, Counter<u64>>>,
    gauges: Mutex<HashMap<String, Gauge<f64>>>,
    histograms: Mutex<HashMap<String, Histogram<f64>>>,
}

impl Otlp {
    pub(super) async fn start(url: &str, prefix: &str, version: &str) -> anyhow::Result<Self> {
        // The exporter would accept many malformed URLs and then send nowhere; fail start instead.
        let uri: hyper::Uri = url
            .parse()
            .map_err(|_| anyhow!("otlp: {url:?} is not an http(s) URL"))?;
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.host().is_none_or(str::is_empty)
        {
            bail!("otlp: {url:?} is not an http(s) URL");
        }

        // The blocking HTTP client can't be created on an async thread.
        let (url, prefix_owned, version) =
            (url.to_string(), prefix.to_string(), version.to_string());
        let provider = tokio::task::spawn_blocking(move || -> anyhow::Result<SdkMeterProvider> {
            // https uses rustls with ring: aws-lc, reqwest's default, needs a heavier C build
            // (cmake/NASM on some targets). rustls deprecates ring's provider only for lacking
            // post-quantum key exchange, which metrics export can do without.
            // Ignore "already installed".
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let exporter = MetricExporter::builder()
                .with_http()
                .with_endpoint(url)
                .build()
                .context("otlp")?;
            let mut resource =
                Resource::builder().with_attribute(KeyValue::new("service.version", version));
            // The environment (OTEL_SERVICE_NAME) wins, as in the Go template.
            if std::env::var_os("OTEL_SERVICE_NAME").is_none() && !prefix_owned.is_empty() {
                resource = resource.with_service_name(prefix_owned);
            }
            Ok(SdkMeterProvider::builder()
                .with_periodic_exporter(exporter)
                .with_resource(resource.build())
                .build())
        })
        .await
        .context("otlp")??;

        let meter =
            provider.meter_with_scope(InstrumentationScope::builder(prefix.to_string()).build());
        Ok(Self {
            prefix: prefix.to_string(),
            provider,
            meter,
            counters: Mutex::new(HashMap::new()),
            gauges: Mutex::new(HashMap::new()),
            histograms: Mutex::new(HashMap::new()),
        })
    }

    pub(super) async fn close(&self, timeout: Duration) -> anyhow::Result<()> {
        let provider = self.provider.clone();
        // Shutdown flushes with the blocking client.
        let shutdown = tokio::task::spawn_blocking(move || provider.shutdown());
        match tokio::time::timeout(timeout, shutdown).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(anyhow!("otlp: {e}")),
            Ok(Err(e)) => Err(anyhow!("otlp: {e}")),
            Err(_) => Err(anyhow!("otlp: flushing took longer than {timeout:?}")),
        }
    }

    /// Returns the cached instrument for `name`, creating it with `create`.
    fn instrument<T: Clone>(
        &self,
        cache: &Mutex<HashMap<String, T>>,
        name: &str,
        create: impl FnOnce(String) -> T,
    ) -> T {
        let full = join(&self.prefix, ".", name);
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(full.clone())
            .or_insert_with(|| create(full))
            .clone()
    }
}

impl Sink for Otlp {
    fn count(&self, name: &str, n: u64, tags: &[Tag]) {
        self.instrument(&self.counters, name, |n| self.meter.u64_counter(n).build())
            .add(n, &attributes(tags));
    }

    fn gauge(&self, name: &str, value: f64, tags: &[Tag]) {
        self.instrument(&self.gauges, name, |n| self.meter.f64_gauge(n).build())
            .record(value, &attributes(tags));
    }

    fn observe(&self, name: &str, value: f64, tags: &[Tag]) {
        self.instrument(&self.histograms, name, |n| {
            self.meter.f64_histogram(n).build()
        })
        .record(value, &attributes(tags));
    }
}

fn attributes(tags: &[Tag]) -> Vec<KeyValue> {
    tags.iter()
        .map(|(k, v)| KeyValue::new((*k).to_string(), (*v).to_string()))
        .collect()
}
