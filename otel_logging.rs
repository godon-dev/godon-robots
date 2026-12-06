//! The engine's otel wire, ported from the controller's
//! src/otel_logging.rs with one adaptation: robots keeps its
//! stderr tier. The controller replaced its logger with the bridge
//! entirely; the engine's windmill job logs (stderr) are the
//! fallback diagnosis path when the collector is down — so one
//! fan-out logger serves both sinks: env_logger to stderr (the
//! two-tier #273 behavior unchanged) and the OpenTelemetry bridge
//! to OTLP/HTTP (the loki wire the estate reads). Endpoint and
//! service name come from the same two env vars the controller
//! reads, same defaults; the env var carries the collector BASE
//! url and the signal path (/v1/logs) is appended here. Export
//! failures drop in the background — the door never waits on
//! telemetry. The exit path (emit_result) flushes the provider:
//! the batch timer thread dies with the process, and python's
//! atexit hook is this half. ONE filter decides for both sinks, the
//! stderr tier's — the collector tier ships what the stderr tier
//! prints, and the facade's ceiling is the highest level that filter
//! names. Debug on demand, then, is a filter directive, never a
//! collector-side drop. The filter is read from GODON_ENGINE_LOG
//! when set, else RUST_LOG, else `info`: on the estate windmill pins
//! RUST_LOG=info on every bash job (its bash executor sets it after
//! the whitelisted env), so RUST_LOG is not the engine's to set there
//! — GODON_ENGINE_LOG is the knob the chart passes.

use std::sync::OnceLock;

use log::{Log, Metadata, Record};
use opentelemetry::KeyValue;
use opentelemetry_appender_log::OpenTelemetryLogBridge;
use opentelemetry_otlp::LogExporter;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::Resource;

/// The provider stays reachable for the whole process so the exit
/// path can flush it (the bridge only holds an internal handle).
static LOGGER_PROVIDER: OnceLock<SdkLoggerProvider> = OnceLock::new();

/// The filter both tiers obey: `GODON_ENGINE_LOG` when set (blank
/// counts as unset), else `RUST_LOG` when set, else `info`.
fn filter_spec(engine_log: Option<&str>, rust_log: Option<&str>) -> String {
    fn clean(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|s| !s.is_empty())
    }
    clean(engine_log)
        .or(clean(rust_log))
        .unwrap_or("info")
        .to_string()
}

/// One `log` facade, two sinks: stderr keeps the windmill job log
/// alive, the bridge carries the same records to loki via the
/// collector. Neither sink sees the other fail. The stderr tier's
/// filter stands for both: the bridge's own `enabled` asks the
/// provider, which answers yes to every record from outside the
/// otel pipeline itself.
struct FanOutLogger {
    stderr: env_logger::Logger,
    otel: OpenTelemetryLogBridge<SdkLoggerProvider, SdkLogger>,
}

impl FanOutLogger {
    fn new(stderr: env_logger::Logger, provider: &SdkLoggerProvider) -> Self {
        Self {
            stderr,
            otel: OpenTelemetryLogBridge::new(provider),
        }
    }

    /// The highest level the stderr tier's filter names — the
    /// facade's ceiling: a level no directive names is never
    /// formatted for either sink.
    fn ceiling(&self) -> log::LevelFilter {
        self.stderr.filter()
    }
}

impl Log for FanOutLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.stderr.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        if self.stderr.matches(record) {
            self.stderr.log(record);
            self.otel.log(record);
        }
    }

    fn flush(&self) {
        self.stderr.flush();
        self.otel.flush();
    }
}

pub fn init_telemetry() {
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").unwrap_or_else(|_| {
        "http://godon-observability-opentelemetry-collector.godon-observability.svc.cluster.local:4318"
            .to_string()
    });
    let service_name =
        std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "godon-robots".to_string());

    let exporter = LogExporter::builder()
        .with_http()
        .with_endpoint(format!("{endpoint}/v1/logs"))
        .build()
        .expect("build the OTLP log exporter");

    let resource = Resource::builder()
        .with_attributes([KeyValue::new("service.name", service_name)])
        .build();

    let provider = SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build();
    let provider = LOGGER_PROVIDER.get_or_init(|| provider);

    let spec = filter_spec(
        std::env::var("GODON_ENGINE_LOG").ok().as_deref(),
        std::env::var("RUST_LOG").ok().as_deref(),
    );
    let stderr = env_logger::Builder::new().parse_filters(&spec).build();
    let logger = FanOutLogger::new(stderr, provider);
    let ceiling = logger.ceiling();
    log::set_boxed_logger(Box::new(logger)).expect("install the fan-out logger");
    log::set_max_level(ceiling);
    log::info!("log filter: {spec}");
}

/// Flush pending records to the collector before the process exits.
/// Called from emit_result — every component's terminal beat — so a
/// one-shot job hands its logs over on the way out instead of
/// racing the batch timer. Never blocks on retries.
pub fn shutdown_telemetry() {
    if let Some(provider) = LOGGER_PROVIDER.get() {
        let _ = provider.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::{Level, LevelFilter};
    use opentelemetry::logs::AnyValue;
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::logs::{LogBatch, LogExporter};
    use std::fmt;
    use std::sync::{Arc, Mutex};

    /// The chart's `rustLog`: everything at info, the engine's own
    /// crates at debug.
    const CHART_FILTER: &str = "info,godon_engine=debug";

    /// What reached the collector: (target, body) per record.
    type Shipped = Vec<(String, String)>;

    /// A collector that keeps every record handed to it, read by the
    /// test after the logger call returned (the simple processor
    /// exports synchronously).
    #[derive(Clone, Debug, Default)]
    struct CapturingExporter {
        shipped: Arc<Mutex<Shipped>>,
    }

    impl CapturingExporter {
        fn shipped(&self) -> Shipped {
            self.shipped.lock().expect("the capture's lock").clone()
        }
    }

    impl LogExporter for CapturingExporter {
        async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
            let mut shipped = self.shipped.lock().expect("the capture's lock");
            for (record, _scope) in batch.iter() {
                let target = record.target().map(|t| t.to_string()).unwrap_or_default();
                let body = match record.body() {
                    Some(AnyValue::String(s)) => s.as_str().to_string(),
                    other => format!("{other:?}"),
                };
                shipped.push((target, body));
            }
            Ok(())
        }
    }

    /// The logger with its stderr tier built from a filter STRING (the
    /// env is the process's and tests share it) writing to the sink, and
    /// its collector tier over the capturing exporter. The provider
    /// stays alive with the logger.
    fn logger_under(
        rust_log: &str,
        exporter: &CapturingExporter,
    ) -> (FanOutLogger, SdkLoggerProvider) {
        let stderr = env_logger::Builder::new()
            .parse_filters(rust_log)
            .target(env_logger::Target::Pipe(Box::new(std::io::sink())))
            .build();
        let provider = SdkLoggerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        (FanOutLogger::new(stderr, &provider), provider)
    }

    /// A record as the `log` macros would make it: level, target, body.
    /// The body is a literal at the call site, so nothing borrowed
    /// outlives the call.
    fn record<'a>(level: Level, target: &'a str, body: fmt::Arguments<'a>) -> Record<'a> {
        let mut builder = Record::builder();
        builder.level(level).target(target).args(body).build()
    }

    fn metadata<'a>(level: Level, target: &'a str) -> Metadata<'a> {
        let mut builder = Metadata::builder();
        builder.level(level).target(target).build()
    }

    #[test]
    fn a_debug_record_from_a_crate_the_filter_does_not_name_is_not_shipped() {
        let exporter = CapturingExporter::default();
        let (logger, _provider) = logger_under(CHART_FILTER, &exporter);
        assert!(!logger.enabled(&metadata(Level::Debug, "tokio_postgres::query")));
        logger.log(&record(
            Level::Debug,
            "tokio_postgres::query",
            format_args!("executing query: SELECT COUNT(*) AS n FROM trials"),
        ));
        assert!(
            exporter.shipped().is_empty(),
            "shipped: {:?}",
            exporter.shipped()
        );
    }

    #[test]
    fn an_info_record_is_shipped() {
        let exporter = CapturingExporter::default();
        let (logger, _provider) = logger_under(CHART_FILTER, &exporter);
        assert!(logger.enabled(&metadata(Level::Info, "godon_engine::worker_loop")));
        logger.log(&record(
            Level::Info,
            "godon_engine::worker_loop",
            format_args!("trial 7 state=hold"),
        ));
        assert_eq!(
            exporter.shipped(),
            vec![(
                "godon_engine::worker_loop".to_string(),
                "trial 7 state=hold".to_string()
            )]
        );
    }

    #[test]
    fn a_crate_the_filter_names_at_debug_still_ships_its_debug_lines() {
        let exporter = CapturingExporter::default();
        let (logger, _provider) = logger_under(CHART_FILTER, &exporter);
        assert!(logger.enabled(&metadata(Level::Debug, "godon_engine::coordinator_walk")));
        logger.log(&record(
            Level::Debug,
            "godon_engine::coordinator_walk",
            format_args!("PROBE override param unknown to this strain: x — clearing"),
        ));
        let shipped = exporter.shipped();
        assert_eq!(shipped.len(), 1);
        assert_eq!(shipped[0].0, "godon_engine::coordinator_walk");
    }

    #[test]
    fn a_diagnostic_filter_turns_the_statements_on() {
        let exporter = CapturingExporter::default();
        let (logger, _provider) =
            logger_under("info,godon_engine=debug,tokio_postgres=debug", &exporter);
        logger.log(&record(
            Level::Debug,
            "tokio_postgres::query",
            format_args!("executing query: SELECT 1"),
        ));
        assert_eq!(exporter.shipped().len(), 1);
    }

    #[test]
    fn the_ceiling_is_the_filter_s_not_always_debug() {
        let exporter = CapturingExporter::default();
        let (logger, _provider) = logger_under(CHART_FILTER, &exporter);
        assert_eq!(logger.ceiling(), LevelFilter::Debug);
        let (logger, _provider) = logger_under("info", &exporter);
        assert_eq!(logger.ceiling(), LevelFilter::Info);
    }

    #[test]
    fn the_filter_is_the_engine_s_knob_first_then_rust_log_then_info() {
        assert_eq!(
            filter_spec(Some("info,godon_engine=debug"), Some("info")),
            "info,godon_engine=debug"
        );
        assert_eq!(filter_spec(None, Some("debug")), "debug");
        assert_eq!(filter_spec(None, None), "info");
        assert_eq!(filter_spec(Some("  "), Some("info")), "info");
        assert_eq!(filter_spec(Some("  "), Some("debug")), "debug");
        assert_eq!(filter_spec(Some("  "), None), "info");
    }

    #[test]
    fn the_knob_s_directive_reaches_the_collector_tier() {
        // The estate's shape: windmill pins RUST_LOG=info on the job; the knob names the engine at debug.
        let spec = filter_spec(Some("info,godon_engine=debug"), Some("info"));
        let exporter = CapturingExporter::default();
        let (logger, _provider) = logger_under(&spec, &exporter);
        logger.log(&record(
            Level::Debug,
            "godon_engine::coordinator_walk",
            format_args!("PROBE_PUSH: param=param_0 level=75"),
        ));
        logger.log(&record(
            Level::Debug,
            "tokio_postgres::query",
            format_args!("executing statement  with parameters"),
        ));
        let shipped = exporter.shipped();
        assert_eq!(shipped.len(), 1);
        assert_eq!(shipped[0].0, "godon_engine::coordinator_walk");
    }
}
