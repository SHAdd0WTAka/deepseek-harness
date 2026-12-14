//! DeepSeek account OAuth device-flow sign-in and local token storage.
//! Tokens are persisted to `$DSH_HOME/account.json` with mode 0600.

use std::path::PathBuf;
use std::time::Duration;

use dsh_config::AccountSettings;
use dsh_core::{HarnessError, Result, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountTokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
}

impl AccountTokens {
    pub fn is_expired(&self) -> bool {
        self.expires_at
            .map(|e| e <= now_ms().saturating_add(30_000))
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

pub fn account_path() -> PathBuf {
    dsh_config::dsh_home().join("account.json")
}

pub fn load_tokens() -> Option<AccountTokens> {
    let text = std::fs::read_to_string(account_path()).ok()?;
    serde_json::from_str::<AccountTokens>(&text).ok()
}

pub fn save_tokens(tokens: &AccountTokens) -> Result<()> {
    let path = account_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(tokens)? + "\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn clear_tokens() -> Result<()> {
    let path = account_path();
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn require_settings(settings: Option<AccountSettings>) -> Result<AccountSettings> {
    let cfg = settings.ok_or_else(|| {
        HarnessError::new(
            "ACCOUNT_NOT_CONFIGURED",
            "account sign-in is not configured: set settings.account.device_authorization_endpoint, token_endpoint, and client_id",
        )
    })?;
    if cfg.device_authorization_endpoint.trim().is_empty()
        || cfg.token_endpoint.trim().is_empty()
        || cfg.client_id.trim().is_empty()
    {
        return Err(HarnessError::new(
            "ACCOUNT_NOT_CONFIGURED",
            "account sign-in requires device_authorization_endpoint, token_endpoint, and client_id",
        ));
    }
    Ok(cfg)
}

pub async fn start_device_flow(settings: Option<AccountSettings>) -> Result<DeviceAuthorization> {
    let cfg = require_settings(settings)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| HarnessError::new("ACCOUNT_FAILED", e.to_string()))?;
    let mut form = vec![("client_id", cfg.client_id.clone())];
    if let Some(scope) = cfg.scope.clone() {
        if !scope.trim().is_empty() {
            form.push(("scope", scope));
        }
    }
    let resp = client
        .post(&cfg.device_authorization_endpoint)
        .form(&form)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|e| HarnessError::new("ACCOUNT_FAILED", format!("device authorization request failed: {e}")))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(HarnessError::new(
            "ACCOUNT_FAILED",
            format!("device authorization failed (HTTP {}): {text}", status.as_u16()),
        ));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| HarnessError::new("ACCOUNT_FAILED", format!("invalid device authorization response: {e}")))?;
    let device_code = value
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or_else(|| HarnessError::new("ACCOUNT_FAILED", "response missing device_code"))?
        .to_string();
    let user_code = value
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or_else(|| HarnessError::new("ACCOUNT_FAILED", "response missing user_code"))?
        .to_string();
    let verification_uri = value
        .get("verification_uri")
        .or_else(|| value.get("verification_url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let verification_uri_complete = value
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(DeviceAuthorization {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        expires_in: value.get("expires_in").and_then(Value::as_u64).unwrap_or(900),
        interval: value.get("interval").and_then(Value::as_u64).unwrap_or(5),
    })
}

fn parse_token_response(value: &Value, previous_refresh: Option<String>) -> AccountTokens {
    let expires_in = value.get("expires_in").and_then(Value::as_u64);
    AccountTokens {
        access_token: value
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        refresh_token: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(previous_refresh),
        token_type: value.get("token_type").and_then(Value::as_str).map(str::to_string),
        expires_at: expires_in.map(|s| now_ms().saturating_add(s.saturating_mul(1000))),
        account_id: value
            .get("account_id")
            .or_else(|| value.get("user_id"))
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string()))),
        email: value.get("email").and_then(Value::as_str).map(str::to_string),
    }
}

pub async fn poll_device_token(
    settings: Option<AccountSettings>,
    auth: &DeviceAuthorization,
    timeout: Option<Duration>,
) -> Result<AccountTokens> {
    let cfg = require_settings(settings)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| HarnessError::new("ACCOUNT_FAILED", e.to_string()))?;
    let started = tokio::time::Instant::now();
    let deadline = started + timeout.unwrap_or_else(|| Duration::from_secs(auth.expires_in.max(1)));
    let mut interval = Duration::from_secs(auth.interval.max(1));
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(HarnessError::new("ACCOUNT_EXPIRED", "device authorization expired"));
        }
        let resp = client
            .post(&cfg.token_endpoint)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", auth.device_code.as_str()),
                ("client_id", cfg.client_id.as_str()),
            ])
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| HarnessError::new("ACCOUNT_FAILED", format!("token request failed: {e}")))?;
        let status = resp.status();
        let value: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() && value.get("access_token").and_then(Value::as_str).is_some() {
            let tokens = parse_token_response(&value, load_tokens().and_then(|t| t.refresh_token));
            save_tokens(&tokens)?;
            return Ok(tokens);
        }
        let err = value.get("error").and_then(Value::as_str).unwrap_or("");
        match err {
            "authorization_pending" => {}
            "slow_down" => {
                interval += Duration::from_secs(5);
            }
            "expired_token" => {
                return Err(HarnessError::new("ACCOUNT_EXPIRED", "device code expired"));
            }
            "access_denied" => {
                return Err(HarnessError::new("ACCOUNT_DENIED", "sign-in was denied"));
            }
            other => {
                let desc = value
                    .get("error_description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return Err(HarnessError::new(
                    "ACCOUNT_FAILED",
                    format!("token endpoint error {other} {desc} (HTTP {})", status.as_u16()),
                ));
            }
        }
        tokio::time::sleep(interval.min(Duration::from_secs(5))).await;
    }
}

pub async fn refresh_tokens(settings: Option<AccountSettings>, tokens: &AccountTokens) -> Result<AccountTokens> {
    let cfg = require_settings(settings)?;
    let refresh = tokens.refresh_token.clone().ok_or_else(|| {
        HarnessError::new("ACCOUNT_NO_REFRESH", "account token has no refresh token")
    })?;
    let client = reqwest::Client::new();
    let resp = client
        .post(&cfg.token_endpoint)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.as_str()),
            ("client_id", cfg.client_id.as_str()),
        ])
        .send()
        .await
        .map_err(|e| HarnessError::new("ACCOUNT_FAILED", e.to_string()))?;
    let status = resp.status();
    let value: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() || value.get("access_token").and_then(Value::as_str).is_none() {
        return Err(HarnessError::new(
            "ACCOUNT_REFRESH_FAILED",
            format!("token refresh failed (HTTP {})", status.as_u16()),
        ));
    }
    let fresh = parse_token_response(&value, Some(refresh));
    save_tokens(&fresh)?;
    Ok(fresh)
}

pub async fn login(settings: Option<AccountSettings>, timeout: Option<Duration>) -> Result<AccountTokens> {
    let auth = start_device_flow(settings.clone()).await?;
    println!("Open {} and enter code {}", auth.verification_uri, auth.user_code);
    if let Some(url) = &auth.verification_uri_complete {
        println!("Or open directly: {url}");
    }
    poll_device_token(settings, &auth, timeout).await
}

pub fn status() -> Value {
    match load_tokens() {
        Some(t) => serde_json::json!({
            "signedIn": true,
            "accountId": t.account_id,
            "email": t.email,
            "expiresAt": t.expires_at,
            "expired": t.is_expired(),
            "hasRefreshToken": t.refresh_token.is_some(),
        }),
        None => serde_json::json!({"signedIn": false}),
    }
}
