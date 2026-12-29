use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity};
use opentelemetry::metrics::{AsyncInstrument, Meter, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_otlp::{LogExporter, MetricExporter, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::Resource;
use serde_json::{json, Value as Json};

use crate::{Config, OtlpConfig};

const SERVICE_NAME: &str = "supple-companion-host";
const SERVICE_NAMESPACE: &str = "supple";
const INSTRUMENTATION_SCOPE: &str = "supple-companion-host";

static GLOBAL: OnceLock<Arc<Telemetry>> = OnceLock::new();

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn basic_auth_header(instance_id: &str, token: &str) -> String {
    format!(
        "Basic {}",
        base64_encode(format!("{}:{}", instance_id.trim(), token.trim()).as_bytes())
    )
}

#[derive(Default)]
pub struct TelemetryData {
    pub snapshot: Option<Json>,
    pub snapshot_count: u64,
    pub last_snapshot_ts: Option<i64>,
    pub store_revision: Option<u64>,
}

type SharedData = Arc<Mutex<TelemetryData>>;

pub struct Telemetry {
    data: SharedData,
    logger: Option<SdkLogger>,
    logger_provider: Option<SdkLoggerProvider>,
    meter_provider: Option<SdkMeterProvider>,
}

impl Telemetry {
    fn disabled(data: SharedData) -> Self {
        Self {
            data,
            logger: None,
            logger_provider: None,
            meter_provider: None,
        }
    }

    pub fn update_snapshot(&self, snapshot: &Json, snapshot_count: u64) {
        let ts = snapshot
            .get("capturedAt")
            .and_then(Json::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp());
        let revision = snapshot.get("revision").and_then(Json::as_u64);
        let mut data = self.data.lock().unwrap_or_else(|p| p.into_inner());
        data.snapshot = Some(snapshot.clone());
        data.snapshot_count = snapshot_count;
        if ts.is_some() {
            data.last_snapshot_ts = ts;
        }
        if revision.is_some() {
            data.store_revision = revision;
        }
    }

    pub fn set_store_revision(&self, revision: u64) {
        let mut data = self.data.lock().unwrap_or_else(|p| p.into_inner());
        data.store_revision = Some(revision);
    }

    pub fn data(&self) -> SharedData {
        self.data.clone()
    }

    fn emit(&self, timestamp: SystemTime, severity: Severity, event: &str, message: String, attrs: Vec<(&'static str, AnyValue)>) {
        let Some(logger) = &self.logger else {
            return;
        };
        let mut record = logger.create_log_record();
        record.set_timestamp(timestamp);
        record.set_observed_timestamp(SystemTime::now());
        record.set_severity_number(severity);
        record.set_severity_text(severity_text(severity));
        record.set_body(AnyValue::String(message.into()));
        record.add_attribute("event", AnyValue::String(event.to_string().into()));
        for (key, value) in attrs {
            record.add_attribute(key, value);
        }
        logger.emit(record);
    }

    pub fn log_event(&self, severity: Severity, event: &str, message: String) {
        self.emit(SystemTime::now(), severity, event, message, Vec::new());
    }

    pub fn emit_snapshot_log(&self, snapshot: &Json) {
        let timestamp = snapshot
            .get("capturedAt")
            .and_then(Json::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(SystemTime::from)
            .unwrap_or_else(SystemTime::now);
        let body = serde_json::to_string(snapshot).unwrap_or_else(|_| "{}".to_string());
        let characters = snapshot
            .pointer("/characters")
            .and_then(Json::as_array)
            .map(|items| items.len() as i64)
            .unwrap_or(0);
        let attrs = vec![
            (
                "reason",
                AnyValue::String(
                    snapshot
                        .get("reason")
                        .and_then(Json::as_str)
                        .unwrap_or("unknown")
                        .to_string()
                        .into(),
                ),
            ),
            (
                "changed",
                AnyValue::Boolean(snapshot.get("changed").and_then(Json::as_bool).unwrap_or(false)),
            ),
            (
                "revision",
                AnyValue::Int(snapshot.get("revision").and_then(Json::as_i64).unwrap_or(0)),
            ),
            ("characters", AnyValue::Int(characters)),
            (
                "schema",
                AnyValue::Int(snapshot.get("schema").and_then(Json::as_i64).unwrap_or(1)),
            ),
        ];
        self.emit(timestamp, Severity::Info, "snapshot", body, attrs);
    }

    #[cfg(test)]
    pub fn force_flush(&self) {
        if let Some(provider) = &self.meter_provider {
            let _ = provider.force_flush();
        }
        if let Some(provider) = &self.logger_provider {
            let _ = provider.force_flush();
        }
    }

    pub fn shutdown(&self) {
        if let Some(provider) = &self.logger_provider {
            let _ = provider.shutdown();
        }
        if let Some(provider) = &self.meter_provider {
            let _ = provider.shutdown();
        }
    }
}

fn severity_text(severity: Severity) -> &'static str {
    match severity {
        Severity::Error | Severity::Error2 | Severity::Error3 | Severity::Error4 => "ERROR",
        Severity::Warn | Severity::Warn2 | Severity::Warn3 | Severity::Warn4 => "WARN",
        Severity::Debug | Severity::Debug2 | Severity::Debug3 | Severity::Debug4 => "DEBUG",
        Severity::Trace | Severity::Trace2 | Severity::Trace3 | Severity::Trace4 => "TRACE",
        _ => "INFO",
    }
}

pub fn set_global(telemetry: Arc<Telemetry>) {
    let _ = GLOBAL.set(telemetry);
}

pub fn global() -> Option<&'static Arc<Telemetry>> {
    GLOBAL.get()
}

pub fn host_log(severity: Severity, event: &'static str, message: &str) {
    if let Some(telemetry) = global() {
        telemetry.log_event(severity, event, message.to_string());
    }
}

fn signal_url(base: &str, signal: &str) -> String {
    format!("{}/v1/{}", base.trim_end_matches('/'), signal)
}

fn resolved_endpoint(otlp: &OtlpConfig) -> String {
    std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| otlp.endpoint.trim().trim_end_matches('/').to_string())
}

fn resolved_headers(otlp: &OtlpConfig) -> HashMap<String, String> {
    if let Ok(raw) = std::env::var("OTEL_EXPORTER_OTLP_HEADERS") {
        let mut headers = HashMap::new();
        for pair in raw.split(',') {
            if let Some((key, value)) = pair.split_once('=') {
                let key = key.trim();
                if !key.is_empty() {
                    headers.insert(key.to_ascii_lowercase(), value.trim().to_string());
                }
            }
        }
        if !headers.is_empty() {
            return headers;
        }
    }
    HashMap::from([(
        "authorization".to_string(),
        basic_auth_header(&otlp.instance_id, &otlp.token),
    )])
}

fn resource(otlp: &OtlpConfig) -> Resource {
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string());
    Resource::builder()
        .with_service_name(SERVICE_NAME)
        .with_attributes(vec![
            KeyValue::new("service.namespace", SERVICE_NAMESPACE),
            KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
            KeyValue::new("service.instance.id", host.clone()),
            KeyValue::new("host.name", host),
            KeyValue::new("deployment.environment", otlp.environment.clone()),
        ])
        .build()
}

pub fn init(config: &Config, data: SharedData) -> Result<Arc<Telemetry>, String> {
    let otlp = &config.otlp;
    if !otlp.enabled {
        return Ok(Arc::new(Telemetry::disabled(data)));
    }
    if !otlp.metrics_enabled && !otlp.logs_enabled {
        return Ok(Arc::new(Telemetry::disabled(data)));
    }
    let endpoint = resolved_endpoint(otlp);
    if endpoint.is_empty() {
        return Err("OTLP is enabled but no endpoint is configured.".to_string());
    }
    if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
        return Err(format!("OTLP endpoint must start with https:// or http://: {endpoint}"));
    }
    let headers = resolved_headers(otlp);
    let resource = resource(otlp);

    let mut meter_provider = None;
    if otlp.metrics_enabled {
        let exporter = MetricExporter::builder()
            .with_http()
            .with_endpoint(signal_url(&endpoint, "metrics"))
            .with_headers(headers.clone())
            .with_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("Could not build metrics exporter: {e}"))?;
        let interval = Duration::from_secs(otlp.metrics_interval_seconds.max(5));
        let reader = PeriodicReader::builder(exporter).with_interval(interval).build();
        let provider = SdkMeterProvider::builder()
            .with_reader(reader)
            .with_resource(resource.clone())
            .build();
        register_gauges(&provider.meter(INSTRUMENTATION_SCOPE), data.clone());
        meter_provider = Some(provider);
    }

    let mut logger_provider = None;
    let mut logger = None;
    if otlp.logs_enabled {
        let exporter = LogExporter::builder()
            .with_http()
            .with_endpoint(signal_url(&endpoint, "logs"))
            .with_headers(headers)
            .with_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("Could not build logs exporter: {e}"))?;
        let provider = SdkLoggerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(resource)
            .build();
        logger = Some(provider.logger(INSTRUMENTATION_SCOPE));
        logger_provider = Some(provider);
    }

    Ok(Arc::new(Telemetry {
        data,
        logger,
        logger_provider,
        meter_provider,
    }))
}

fn created_characters(snapshot: &Json) -> Vec<&Json> {
    snapshot
        .get("characters")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|chr| chr.get("status").and_then(Json::as_str) == Some("created"))
                .collect()
        })
        .unwrap_or_default()
}

fn character_attributes(chr: &Json) -> Vec<KeyValue> {
    let text = |key: &str| chr.get(key).and_then(Json::as_str).unwrap_or("").to_string();
    vec![
        KeyValue::new("character_id", text("id")),
        KeyValue::new("character", text("name")),
        KeyValue::new("class", text("class")),
        KeyValue::new("faction", text("faction")),
        KeyValue::new("race", text("race")),
        KeyValue::new("status", text("status")),
    ]
}

fn observe_character_gauge<F>(meter: &Meter, name: &'static str, description: &'static str, data: &SharedData, observe: F)
where
    F: Fn(&dyn AsyncInstrument<u64>, &Json, &[KeyValue]) + Send + Sync + 'static,
{
    let shared = data.clone();
    meter
        .u64_observable_gauge(name)
        .with_description(description)
        .with_callback(move |observer| {
            let snapshot = match shared.lock().unwrap_or_else(|p| p.into_inner()).snapshot.clone() {
                Some(snapshot) => snapshot,
                None => return,
            };
            for chr in created_characters(&snapshot) {
                let attrs = character_attributes(chr);
                observe(observer, chr, &attrs);
            }
        })
        .build();
}

fn register_gauges(meter: &Meter, data: SharedData) {
    {
        let shared = data.clone();
        meter
            .u64_observable_gauge("supple.character.info")
            .with_description("One series per character (created or planned) carrying identity labels")
            .with_callback(move |observer| {
                let snapshot = match shared.lock().unwrap_or_else(|p| p.into_inner()).snapshot.clone() {
                    Some(snapshot) => snapshot,
                    None => return,
                };
                let Some(characters) = snapshot.get("characters").and_then(Json::as_array) else {
                    return;
                };
                for chr in characters {
                    let mut attrs = character_attributes(chr);
                    attrs.push(KeyValue::new(
                        "role",
                        chr.get("role").and_then(Json::as_str).unwrap_or("").to_string(),
                    ));
                    observer.observe(1, &attrs);
                }
            })
            .build();
    }
    observe_character_gauge(meter, "supple.character.level", "Level of each created character", &data, |observer, chr, attrs| {
        if let Some(level) = chr.get("level").and_then(Json::as_u64) {
            observer.observe(level, attrs);
        }
    });

    {
        let shared = data.clone();
        meter
            .u64_observable_gauge("supple.character.profession.skill")
            .with_description("Profession skill rank (0-300) per known profession")
            .with_callback(move |observer| {
                let snapshot = match shared.lock().unwrap_or_else(|p| p.into_inner()).snapshot.clone() {
                    Some(snapshot) => snapshot,
                    None => return,
                };
                for chr in created_characters(&snapshot) {
                    if let Some(skills) = chr.get("professionSkill").and_then(Json::as_object) {
                        for (profession, rank) in skills {
                            if let Some(rank) = rank.as_u64() {
                                let mut attrs = character_attributes(chr);
                                attrs.push(KeyValue::new("profession", profession.clone()));
                                observer.observe(rank, &attrs);
                            }
                        }
                    }
                }
            })
            .build();
    }

    observe_character_gauge(meter, "supple.character.talent_points_available", "Talent points available for the character level", &data, |observer, chr, attrs| {
        if let Some(value) = chr.pointer("/talentPoints/available").and_then(Json::as_u64) {
            observer.observe(value, attrs);
        }
    });
    observe_character_gauge(meter, "supple.character.talent_points_spent", "Talent points actually spent", &data, |observer, chr, attrs| {
        if let Some(value) = chr.pointer("/talentPoints/spent").and_then(Json::as_u64) {
            observer.observe(value, attrs);
        }
    });
    observe_character_gauge(meter, "supple.character.talent_points_planned", "Talent points in the character plan", &data, |observer, chr, attrs| {
        if let Some(value) = chr.pointer("/talentPoints/planned").and_then(Json::as_u64) {
            observer.observe(value, attrs);
        }
    });
    observe_character_gauge(meter, "supple.character.checklist.done", "Checklist items marked done", &data, |observer, chr, attrs| {
        if let Some(value) = chr.pointer("/checklist/done").and_then(Json::as_u64) {
            observer.observe(value, attrs);
        }
    });
    observe_character_gauge(meter, "supple.character.checklist.total", "Checklist items in total", &data, |observer, chr, attrs| {
        if let Some(value) = chr.pointer("/checklist/total").and_then(Json::as_u64) {
            observer.observe(value, attrs);
        }
    });
    observe_character_gauge(meter, "supple.character.crafting.done", "Crafting items marked done", &data, |observer, chr, attrs| {
        if let Some(value) = chr.pointer("/crafting/done").and_then(Json::as_u64) {
            observer.observe(value, attrs);
        }
    });
    observe_character_gauge(meter, "supple.character.crafting.total", "Crafting items in total", &data, |observer, chr, attrs| {
        if let Some(value) = chr.pointer("/crafting/total").and_then(Json::as_u64) {
            observer.observe(value, attrs);
        }
    });
    observe_character_gauge(meter, "supple.character.currency_copper", "Total currency in copper", &data, |observer, chr, attrs| {
        if let Some(currency) = chr.get("currency").and_then(Json::as_object) {
            let gold = currency.get("gold").and_then(Json::as_u64).unwrap_or(0);
            let silver = currency.get("silver").and_then(Json::as_u64).unwrap_or(0);
            let copper = currency.get("copper").and_then(Json::as_u64).unwrap_or(0);
            observer.observe(gold.saturating_mul(10_000).saturating_add(silver.saturating_mul(100)).saturating_add(copper), attrs);
        }
    });

    {
        let shared = data.clone();
        meter
            .u64_observable_gauge("supple.roster.characters")
            .with_description("Roster count by status")
            .with_callback(move |observer| {
                let snapshot = match shared.lock().unwrap_or_else(|p| p.into_inner()).snapshot.clone() {
                    Some(snapshot) => snapshot,
                    None => return,
                };
                for (status, field) in [("created", "created"), ("planned", "planned")] {
                    if let Some(value) = snapshot.pointer(&format!("/roster/{field}")).and_then(Json::as_u64) {
                        observer.observe(value, &[KeyValue::new("status", status)]);
                    }
                }
            })
            .build();
    }
    {
        let shared = data.clone();
        meter
            .u64_observable_gauge("supple.roster.characters_by_faction")
            .with_description("Roster count by faction")
            .with_callback(move |observer| {
                let snapshot = match shared.lock().unwrap_or_else(|p| p.into_inner()).snapshot.clone() {
                    Some(snapshot) => snapshot,
                    None => return,
                };
                if let Some(factions) = snapshot.pointer("/roster/byFaction").and_then(Json::as_object) {
                    for (faction, count) in factions {
                        if let Some(count) = count.as_u64() {
                            observer.observe(count, &[KeyValue::new("faction", faction.clone())]);
                        }
                    }
                }
            })
            .build();
    }
    {
        let shared = data.clone();
        meter
            .u64_observable_gauge("supple.roster.max_level")
            .with_description("Highest level among created characters")
            .with_callback(move |observer| {
                let snapshot = match shared.lock().unwrap_or_else(|p| p.into_inner()).snapshot.clone() {
                    Some(snapshot) => snapshot,
                    None => return,
                };
                let value = snapshot.pointer("/roster/maxLevel").and_then(Json::as_u64).unwrap_or(0);
                observer.observe(value, &[]);
            })
            .build();
    }
    {
        let shared = data.clone();
        meter
            .u64_observable_gauge("supple.history.snapshots_total")
            .with_description("Number of history snapshots stored")
            .with_callback(move |observer| {
                let count = shared.lock().unwrap_or_else(|p| p.into_inner()).snapshot_count;
                observer.observe(count, &[]);
            })
            .build();
    }
    {
        let shared = data.clone();
        meter
            .i64_observable_gauge("supple.history.last_snapshot_timestamp")
            .with_description("Unix time of the latest snapshot in seconds")
            .with_unit("s")
            .with_callback(move |observer| {
                if let Some(ts) = shared.lock().unwrap_or_else(|p| p.into_inner()).last_snapshot_ts {
                    observer.observe(ts, &[]);
                }
            })
            .build();
    }
    {
        let shared = data.clone();
        meter
            .u64_observable_gauge("supple.store.revision")
            .with_description("Current shared store revision")
            .with_callback(move |observer| {
                if let Some(revision) = shared.lock().unwrap_or_else(|p| p.into_inner()).store_revision {
                    observer.observe(revision, &[]);
                }
            })
            .build();
    }
}

/* ---------------- connection probe (otlp-check / otlp-test) ---------------- */

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub signal: &'static str,
    pub ok: bool,
    pub message: String,
}

impl ProbeOutcome {
    pub fn line(&self) -> String {
        format!("{}: {}", self.signal, self.message)
    }
}

fn now_unix_nanos() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .to_string()
}

fn resource_attributes_json() -> Json {
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string());
    json!([
        { "key": "service.name", "value": { "stringValue": SERVICE_NAME } },
        { "key": "service.namespace", "value": { "stringValue": SERVICE_NAMESPACE } },
        { "key": "service.version", "value": { "stringValue": env!("CARGO_PKG_VERSION") } },
        { "key": "service.instance.id", "value": { "stringValue": host } },
        { "key": "supple.companion.test", "value": { "boolValue": true } }
    ])
}

fn probe_log_payload() -> Json {
    let now = now_unix_nanos();
    json!({
        "resourceLogs": [{
            "resource": { "attributes": resource_attributes_json() },
            "scopeLogs": [{
                "scope": { "name": INSTRUMENTATION_SCOPE, "version": env!("CARGO_PKG_VERSION") },
                "logRecords": [{
                    "timeUnixNano": now,
                    "observedTimeUnixNano": now,
                    "severityNumber": 9,
                    "severityText": "INFO",
                    "body": { "stringValue": "Supple Companion OTLP connection test" },
                    "attributes": [
                        { "key": "event", "value": { "stringValue": "otlp_test" } }
                    ]
                }]
            }]
        }]
    })
}

fn probe_metrics_payload() -> Json {
    let now = now_unix_nanos();
    json!({
        "resourceMetrics": [{
            "resource": { "attributes": resource_attributes_json() },
            "scopeMetrics": [{
                "scope": { "name": INSTRUMENTATION_SCOPE, "version": env!("CARGO_PKG_VERSION") },
                "metrics": [{
                    "name": "supple.companion.otlp_test",
                    "description": "Supple Companion OTLP connection test",
                    "gauge": {
                        "dataPoints": [{
                            "timeUnixNano": now,
                            "asInt": "1",
                            "attributes": [
                                { "key": "source", "value": { "stringValue": "cli" } }
                            ]
                        }]
                    }
                }]
            }]
        }]
    })
}

fn classify_status(signal: &'static str, status: reqwest::StatusCode, body: &str) -> ProbeOutcome {
    if status.is_success() {
        return ProbeOutcome {
            signal,
            ok: true,
            message: format!("OK ({})", status.as_u16()),
        };
    }
    let excerpt: String = body.trim().chars().take(200).collect();
    let message = match status.as_u16() {
        401 => "authentication failed (401): check the instance ID and access token (expired or deleted tokens also return 401)".to_string(),
        403 => "forbidden (403): the token is missing the metrics:write or logs:write scope".to_string(),
        404 => "not found (404): check the OTLP endpoint URL (it must end in /otlp with no /v1 path)".to_string(),
        429 => "rate limited (429): try again shortly".to_string(),
        code if (500..600).contains(&code) => format!("Grafana Cloud error ({code}): try again shortly {}", if excerpt.is_empty() { String::new() } else { format!("- {excerpt}") }),
        code => format!("failed ({code}){}", if excerpt.is_empty() { String::new() } else { format!(": {excerpt}") }),
    };
    ProbeOutcome { signal, ok: false, message }
}

fn classify_error(signal: &'static str, err: &reqwest::Error) -> ProbeOutcome {
    let mut chain = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(next) = source {
        chain.push_str(": ");
        chain.push_str(&next.to_string());
        source = next.source();
    }
    let message = if err.is_timeout() {
        format!("timed out: {chain}")
    } else if err.is_connect() {
        format!("could not connect (check DNS, outbound HTTPS 443 and proxy settings): {chain}")
    } else {
        format!("request failed: {chain}")
    };
    ProbeOutcome { signal, ok: false, message }
}

fn send_probe(client: &reqwest::blocking::Client, signal: &'static str, url: &str, auth_header: &str, payload: &Json) -> ProbeOutcome {
    let response = client
        .post(url)
        .header("authorization", auth_header)
        .header("content-type", "application/json")
        .json(payload)
        .send();
    match response {
        Ok(response) => {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            classify_status(signal, status, &body)
        }
        Err(err) => classify_error(signal, &err),
    }
}

pub fn probe(endpoint: &str, instance_id: &str, token: &str, test_metrics: bool, test_logs: bool) -> Vec<ProbeOutcome> {
    let base = endpoint.trim().trim_end_matches('/');
    if base.is_empty() || !(base.starts_with("https://") || base.starts_with("http://")) {
        let message = "invalid endpoint: it must start with https:// and look like https://otlp-gateway-prod-REGION.grafana.net/otlp".to_string();
        let mut outcomes = Vec::new();
        if test_metrics {
            outcomes.push(ProbeOutcome { signal: "metrics", ok: false, message: message.clone() });
        }
        if test_logs {
            outcomes.push(ProbeOutcome { signal: "logs", ok: false, message });
        }
        return outcomes;
    }
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(format!("supple-companion-host/{}", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            let message = format!("could not build HTTP client: {err}");
            let mut outcomes = Vec::new();
            if test_metrics {
                outcomes.push(ProbeOutcome { signal: "metrics", ok: false, message: message.clone() });
            }
            if test_logs {
                outcomes.push(ProbeOutcome { signal: "logs", ok: false, message });
            }
            return outcomes;
        }
    };
    let auth = basic_auth_header(instance_id, token);
    let mut outcomes = Vec::new();
    if test_metrics {
        outcomes.push(send_probe(
            &client,
            "metrics",
            &signal_url(base, "metrics"),
            &auth,
            &probe_metrics_payload(),
        ));
    }
    if test_logs {
        outcomes.push(send_probe(
            &client,
            "logs",
            &signal_url(base, "logs"),
            &auth,
            &probe_log_payload(),
        ));
    }
    outcomes
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Telemetry>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::extract::State;
    use chrono::Utc;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"123456:glc_abc"), "MTIzNDU2OmdsY19hYmM=");
        assert_eq!(basic_auth_header("123456", "glc_abc"), "Basic MTIzNDU2OmdsY19hYmM=");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn probe_reports_success_and_failures() {
        #[derive(Clone)]
        struct MockState {
            status_metrics: u16,
            status_logs: u16,
            paths: Arc<Mutex<Vec<String>>>,
            auths: Arc<Mutex<Vec<String>>>,
        }
        async fn handle(
            State(state): State<MockState>,
            headers: HeaderMap,
            uri: axum::http::Uri,
            _body: String,
        ) -> (axum::http::StatusCode, &'static str) {
            state.paths.lock().unwrap().push(uri.path().to_string());
            if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
                state.auths.lock().unwrap().push(auth.to_string());
            }
            let status = if uri.path().ends_with("/metrics") {
                state.status_metrics
            } else {
                state.status_logs
            };
            (axum::http::StatusCode::from_u16(status).unwrap(), "{}")
        }

        let state = MockState {
            status_metrics: 200,
            status_logs: 200,
            paths: Arc::new(Mutex::new(Vec::new())),
            auths: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new().route("/otlp/v1/metrics", post(handle)).route("/otlp/v1/logs", post(handle)).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let endpoint = format!("http://{addr}/otlp");
        let ok = tokio::task::spawn_blocking({
            let endpoint = endpoint.clone();
            move || probe(&endpoint, "42", "secret", true, true)
        })
        .await
        .unwrap();
        assert_eq!(ok.len(), 2);
        assert!(ok.iter().all(|o| o.ok));
        assert_eq!(ok[0].line(), "metrics: OK (200)");
        assert_eq!(ok[1].line(), "logs: OK (200)");
        assert_eq!(state.paths.lock().unwrap().as_slice(), &["/otlp/v1/metrics", "/otlp/v1/logs"]);
        assert_eq!(state.auths.lock().unwrap()[0], "Basic NDI6c2VjcmV0");

        // 401 metrics, 403 logs
        let addr2 = {
            let app = Router::new()
                .route("/otlp/v1/metrics", post(handle))
                .route("/otlp/v1/logs", post(handle))
                .with_state(MockState {
                    status_metrics: 401,
                    status_logs: 403,
                    paths: Arc::new(Mutex::new(Vec::new())),
                    auths: Arc::new(Mutex::new(Vec::new())),
                });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            addr
        };
        let failed = tokio::task::spawn_blocking(move || probe(&format!("http://{addr2}/otlp"), "42", "secret", true, true))
            .await
            .unwrap();
        assert!(!failed[0].ok);
        assert!(failed[0].message.contains("401"));
        assert!(!failed[1].ok);
        assert!(failed[1].message.contains("403"));
        assert!(failed[1].message.contains("scope"));

        // Invalid endpoint is rejected without network access.
        let invalid = probe("not-a-url", "42", "secret", true, false);
        assert_eq!(invalid.len(), 1);
        assert!(!invalid[0].ok);
        assert!(invalid[0].message.contains("invalid endpoint"));

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sdk_exports_metrics_and_logs() {
        #[derive(Clone, Default)]
        struct Capture {
            metrics_requests: Arc<AtomicUsize>,
            logs_requests: Arc<AtomicUsize>,
            auths: Arc<Mutex<Vec<String>>>,
            bodies: Arc<Mutex<Vec<Vec<u8>>>>,
        }
        async fn metrics(State(state): State<Capture>, headers: HeaderMap, body: Bytes) -> &'static str {
            state.metrics_requests.fetch_add(1, Ordering::SeqCst);
            if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
                state.auths.lock().unwrap().push(auth.to_string());
            }
            state.bodies.lock().unwrap().push(body.to_vec());
            "{}"
        }
        async fn logs(State(state): State<Capture>, headers: HeaderMap, body: Bytes) -> &'static str {
            state.logs_requests.fetch_add(1, Ordering::SeqCst);
            if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
                state.auths.lock().unwrap().push(auth.to_string());
            }
            state.bodies.lock().unwrap().push(body.to_vec());
            "{}"
        }
        let capture = Capture::default();
        let app = Router::new()
            .route("/otlp/v1/metrics", post(metrics))
            .route("/otlp/v1/logs", post(logs))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let config = Config {
            bind: "127.0.0.1".into(),
            port: 0,
            data_file: "unused".into(),
            token: "lan-token".into(),
            history: crate::HistoryConfig::default(),
            otlp: OtlpConfig {
                enabled: true,
                endpoint: format!("http://{addr}/otlp"),
                instance_id: "7".into(),
                token: "tok".into(),
                metrics_enabled: true,
                logs_enabled: true,
                metrics_interval_seconds: 60,
                environment: "test".into(),
            },
        };
        let data: SharedData = Arc::new(Mutex::new(TelemetryData::default()));
        let telemetry = init(&config, data).unwrap();
        let snapshot = crate::history::build_snapshot(
            Some(&json!({ "characters": [{ "id": "c1", "name": "A", "status": "created", "level": 12, "faction": "horde", "cls": "warrior", "profSkill": { "mining": 50 } }] })),
            1,
            "manual",
            true,
            Utc::now(),
        );
        telemetry.update_snapshot(&snapshot, 1);
        telemetry.emit_snapshot_log(&snapshot);
        telemetry.force_flush();
        // Give the batch log processor and periodic reader a moment to finish the HTTP call.
        for _ in 0..40 {
            if capture.metrics_requests.load(Ordering::SeqCst) > 0 && capture.logs_requests.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        telemetry.shutdown();
        server.abort();

        assert!(capture.metrics_requests.load(Ordering::SeqCst) > 0, "metrics were not exported");
        assert!(capture.logs_requests.load(Ordering::SeqCst) > 0, "logs were not exported");
        assert!(capture.auths.lock().unwrap().iter().all(|a| a == "Basic Nzp0b2s="));
        assert!(capture.bodies.lock().unwrap().iter().all(|b| !b.is_empty()));
    }
}
