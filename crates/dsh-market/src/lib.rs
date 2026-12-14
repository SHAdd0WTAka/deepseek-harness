//! Plugin market client: search and install bundles from a configurable
//! registry into a profile manifest.

use std::time::Duration;

use dsh_core::{HarnessError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketEntry {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default, rename = "downloadUrl")]
    pub download_url: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Clone)]
pub struct MarketClient {
    pub base_url: String,
    client: reqwest::Client,
}

impl MarketClient {
    pub fn new(base_url: &str) -> Result<Self> {
        let base = base_url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err(HarnessError::invalid_args("plugin market URL must be non-empty"));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| HarnessError::new("MARKET_FAILED", e.to_string()))?;
        Ok(Self { base_url: base, client })
    }

    pub async fn search(&self, query: &str) -> Result<Vec<MarketEntry>> {
        let resp = self
            .client
            .get(format!("{}/plugins", self.base_url))
            .query(&[("q", query)])
            .send()
            .await
            .map_err(|e| HarnessError::new("MARKET_FAILED", format!("market request failed: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(HarnessError::new(
                "MARKET_FAILED",
                format!("market returned HTTP {}: {text}", status.as_u16()),
            ));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| HarnessError::new("MARKET_FAILED", format!("invalid market response: {e}")))?;
        let arr = value
            .get("plugins")
            .or_else(|| value.get("items"))
            .or_else(|| value.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| value.as_array().cloned().unwrap_or_default());
        let mut entries = Vec::new();
        for item in arr {
            if let Ok(entry) = serde_json::from_value::<MarketEntry>(item) {
                if query.trim().is_empty()
                    || entry.name.to_lowercase().contains(&query.to_lowercase())
                    || entry
                        .title
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&query.to_lowercase())
                    || entry
                        .description
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&query.to_lowercase())
                {
                    entries.push(entry);
                }
            }
        }
        Ok(entries)
    }

    pub async fn install(&self, profile: &str, package: &str) -> Result<Value> {
        let entries = self.search(package).await.unwrap_or_default();
        let entry = entries
            .iter()
            .find(|e| e.name == package || e.name.ends_with(&format!("/{package}")))
            .cloned();
        let spec = match (&entry, entry.as_ref().and_then(|e| e.version.clone())) {
            (Some(e), Some(v)) => format!("{}@{}", e.name, v),
            (Some(e), None) => e.name.clone(),
            _ => package.to_string(),
        };
        let profile_dir = dsh_config::ensure_profile(profile)?;
        let out = dsh_config::plugin_command(profile, &["add".into(), spec.clone()])?;
        // Persist registry metadata beside the profile for diagnostics.
        let plugins_dir = profile_dir.join("plugins");
        std::fs::create_dir_all(&plugins_dir)?;
        let safe = spec
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
            .collect::<String>();
        let record = json!({
            "package": spec,
            "profile": profile,
            "registry": self.base_url,
            "entry": entry,
            "installedAt": dsh_core::now_ms(),
        });
        std::fs::write(
            plugins_dir.join(format!("{safe}.json")),
            serde_json::to_string_pretty(&record)? + "\n",
        )?;
        if let Some(url) = entry.as_ref().and_then(|e| e.download_url.clone()) {
            // Download the bundle artifact when the registry offers one.
            let resp = self.client.get(&url).send().await;
            if let Ok(resp) = resp {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        std::fs::write(plugins_dir.join(format!("{safe}.bundle")), &bytes)?;
                    }
                }
            }
        }
        Ok(json!({
            "application": "restart-required",
            "nextStep": "Restart the runtime to activate the installed bundle.",
            "package": spec,
            "detail": out,
            "entry": entry,
        }))
    }
}

pub fn list_installed(profile: &str) -> Result<Vec<Value>> {
    let dir = dsh_config::ensure_profile(profile)?.join("plugins");
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().extension().and_then(|x| x.to_str()) == Some("json") {
                if let Ok(text) = std::fs::read_to_string(e.path()) {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        out.push(v);
                    }
                }
            }
        }
    }
    Ok(out)
}
