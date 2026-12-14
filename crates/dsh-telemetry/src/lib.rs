//! Shared OTel-compatible reporting channels: exports harness session/tool/
//! agent events as OTLP/HTTP JSON spans to a configured endpoint.

use std::time::Duration;

use dsh_config::TelemetrySettings;
use dsh_core::{HarnessError, Result, now_ms};
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Clone)]
pub struct TelemetryExporter {
    endpoint: String,
    service_name: String,
    headers: std::collections::BTreeMap<String, String>,
    client: reqwest::Client,
    tx: mpsc::UnboundedSender<Value>,
}

fn hex_id(bytes: usize) -> String {
    let mut out = String::new();
    for _ in 0..bytes {
        out.push_str(&format!("{:02x}", (dsh_core::now_ms() as u8) ^ rand_byte()));
    }
    out
}

fn rand_byte() -> u8 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed);
    ((n >> 24) ^ (n >> 7)) as u8
}

impl TelemetryExporter {
    pub fn new(settings: &TelemetrySettings) -> Result<Self> {
        if settings.endpoint.trim().is_empty() {
            return Err(HarnessError::invalid_args(
                "telemetry endpoint must be non-empty",
            ));
        }
        let base = settings.endpoint.trim().trim_end_matches('/');
        let endpoint = if base.ends_with("/v1/traces") {
            base.to_string()
        } else {
            format!("{base}/v1/traces")
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| HarnessError::new("TELEMETRY_FAILED", e.to_string()))?;
        let send_client = client.clone();
        let send_endpoint = endpoint.clone();
        let send_headers = settings.headers.clone();
        let service = settings
            .service_name
            .clone()
            .unwrap_or_else(|| "deepseek-harness-rust".into());
        tokio::spawn(async move {
            while let Some(span) = rx.recv().await {
                let mut spans = vec![span];
                while spans.len() < 64 {
                    match rx.try_recv() {
                        Ok(s) => spans.push(s),
                        Err(_) => break,
                    }
                }
                let payload = json!({
                    "resourceSpans": [{
                        "resource": {"attributes": [
                            {"key": "service.name", "value": {"stringValue": service}}
                        ]},
                        "scopeSpans": [{
                            "scope": {"name": "dsh-telemetry", "version": env!("CARGO_PKG_VERSION")},
                            "spans": spans
                        }]
                    }]
                });
                let mut req = send_client
                    .post(&send_endpoint)
                    .header("content-type", "application/json")
                    .json(&payload);
                for (k, v) in &send_headers {
                    req = req.header(k, v);
                }
                let _ = req.send().await;
            }
        });
        Ok(Self {
            endpoint,
            service_name: settings
                .service_name
                .clone()
                .unwrap_or_else(|| "deepseek-harness-rust".into()),
            headers: settings.headers.clone(),
            client,
            tx,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// Record one completed span (exported asynchronously in batches).
    pub fn record(&self, name: &str, attributes: Value, duration_ms: u64) {
        let start = now_ms().saturating_sub(duration_ms);
        let span = json!({
            "traceId": hex_id(16),
            "spanId": hex_id(8),
            "name": name,
            "kind": 1,
            "startTimeUnixNano": start.saturating_mul(1_000_000).to_string(),
            "endTimeUnixNano": now_ms().saturating_mul(1_000_000).to_string(),
            "attributes": attrs_to_otel(attributes),
        });
        let _ = self.tx.send(span);
    }

    /// Send one span synchronously (used by tests and explicit flush paths).
    pub async fn export_now(&self, name: &str, attributes: Value, duration_ms: u64) -> Result<()> {
        let start = now_ms().saturating_sub(duration_ms);
        let payload = json!({
            "resourceSpans": [{
                "resource": {"attributes": [
                    {"key": "service.name", "value": {"stringValue": self.service_name}}
                ]},
                "scopeSpans": [{
                    "scope": {"name": "dsh-telemetry", "version": env!("CARGO_PKG_VERSION")},
                    "spans": [{
                        "traceId": hex_id(16),
                        "spanId": hex_id(8),
                        "name": name,
                        "kind": 1,
                        "startTimeUnixNano": start.saturating_mul(1_000_000).to_string(),
                        "endTimeUnixNano": now_ms().saturating_mul(1_000_000).to_string(),
                        "attributes": attrs_to_otel(attributes),
                    }]
                }]
            }]
        });
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .json(&payload);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        req.send()
            .await
            .map_err(|e| HarnessError::new("TELEMETRY_FAILED", e.to_string()))?;
        Ok(())
    }
}

fn attrs_to_otel(value: Value) -> Value {
    let mut attrs = Vec::new();
    if let Value::Object(map) = value {
        for (k, v) in map {
            let val = match v {
                Value::String(s) => json!({"stringValue": s}),
                Value::Bool(b) => json!({"boolValue": b}),
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        json!({"intValue": i.to_string()})
                    } else {
                        json!({"doubleValue": n.as_f64().unwrap_or(0.0)})
                    }
                }
                Value::Null => continue,
                other => json!({"stringValue": other.to_string()}),
            };
            attrs.push(json!({"key": k, "value": val}));
        }
    }
    Value::Array(attrs)
}
