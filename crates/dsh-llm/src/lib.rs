//! LLM capability family: provider-neutral request/stream seam, DeepSeek
//! Messages API adapter, OpenAI-compatible adapter, and route registry.

pub mod deepseek;
pub mod openai;
pub mod sse;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use dsh_config::{ModelConfig, RuntimeConfig, Settings, is_opencode_provider, load_settings};
use dsh_core::{
    CancelToken, ContentBlock, HarnessError, Message, Result, StreamChunk, ToolSchema,
};
use futures::Stream;

pub type ChunkStream = Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send>>;

#[derive(Debug, Clone)]
pub struct GenerateRequest {
    pub provider: String,
    pub model: String,
    pub messages: Vec<Message>,
    pub system: Option<String>,
    pub tools: Vec<ToolSchema>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub reasoning_effort: Option<String>,
    pub thinking: bool,
    pub session_id: Option<String>,
    pub purpose: Option<String>,
    pub cancel: CancelToken,
}

impl GenerateRequest {
    pub fn simple(provider: impl Into<String>, model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            messages,
            system: None,
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            thinking: true,
            session_id: None,
            purpose: None,
            cancel: CancelToken::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub context_window: u64,
    pub max_tokens: u64,
    pub supports_images: bool,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn name(&self) -> &str;
    async fn stream(&self, req: GenerateRequest) -> Result<ChunkStream>;
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(builtin_models(self.name()))
    }
}

pub fn builtin_models(provider: &str) -> Vec<ModelInfo> {
    vec![
        ModelInfo {
            id: "deepseek-flash".into(),
            provider: provider.into(),
            context_window: 1_048_576,
            max_tokens: 256_000,
            supports_images: true,
        },
        ModelInfo {
            id: "deepseek-v4-flash".into(),
            provider: provider.into(),
            context_window: 1_048_576,
            max_tokens: 256_000,
            supports_images: true,
        },
        ModelInfo {
            id: "deepseek-v4-pro".into(),
            provider: provider.into(),
            context_window: 1_048_576,
            max_tokens: 256_000,
            supports_images: false,
        },
        ModelInfo {
            id: "deepseek-chat".into(),
            provider: provider.into(),
            context_window: 131_072,
            max_tokens: 8_192,
            supports_images: false,
        },
        ModelInfo {
            id: "deepseek-reasoner".into(),
            provider: provider.into(),
            context_window: 131_072,
            max_tokens: 65_536,
            supports_images: false,
        },
    ]
}

/// Registry of provider adapters. Routes may be updated live when settings
/// change (web Models page).
pub struct LlmRouter {
    providers: RwLock<HashMap<String, Arc<dyn LlmProvider>>>,
    pub default_provider: String,
    pub default_model: String,
    pub reasoning_effort: String,
    pub thinking: bool,
    pub max_tokens: u64,
    pub cwd: std::path::PathBuf,
}

impl LlmRouter {
    pub fn from_runtime(cfg: &RuntimeConfig) -> Arc<Self> {
        let router = Arc::new(Self {
            providers: RwLock::new(HashMap::new()),
            default_provider: cfg.model.provider.clone(),
            default_model: cfg.model.model.clone(),
            reasoning_effort: cfg.model.reasoning_effort.clone(),
            thinking: cfg.model.thinking,
            max_tokens: cfg.model.max_tokens,
            cwd: cfg.cwd.clone(),
        });
        router.reload(cfg);
        router
    }

    /// (Re)build route registrations from the runtime config and persisted
    /// settings. Existing routes not described by settings are preserved.
    pub fn reload(&self, cfg: &RuntimeConfig) {
        let mut map = self.providers.write().unwrap();
        map.clear();
        let ds = deepseek::DeepSeekProvider::from_model_config(&cfg.model, &cfg.cwd, cfg.include_managed_credentials);
        for route in ["deepseek-official", "deepseek"] {
            map.insert(route.to_string(), Arc::new(ds.clone()) as Arc<dyn LlmProvider>);
        }
        // Account route authenticates with the OAuth account grant, never the API key.
        let mut account_model = cfg.model.clone();
        account_model.provider = "deepseek-account".into();
        if let Some(settings_account) = load_settings().account {
            if let Some(base) = settings_account.api_base_url {
                if !base.trim().is_empty() {
                    account_model.base_url = Some(base);
                }
            }
        }
        if let Some(tokens) = dsh_account::load_tokens() {
            account_model.api_key = Some(tokens.access_token);
        } else {
            account_model.api_key = None;
        }
        map.insert(
            "deepseek-account".to_string(),
            Arc::new(deepseek::DeepSeekProvider::from_model_config(
                &account_model,
                &cfg.cwd,
                false,
            )) as Arc<dyn LlmProvider>,
        );
        // Built-in OpenCode inference routes (OpenAI-compatible). Their API key
        // is read from OPENCODE_API_KEY or OpenCode's local credential store.
        for name in ["opencode-go", "opencode"] {
            let mut opencode_cfg = cfg.model.clone();
            opencode_cfg.provider = name.to_string();
            opencode_cfg.base_url = None;
            opencode_cfg.protocol = Some("openai".to_string());
            opencode_cfg.api_key_env = "OPENCODE_API_KEY".to_string();
            opencode_cfg.apply_provider_defaults();
            map.insert(
                name.to_string(),
                Arc::new(openai::OpenAiProvider::from_model_config(
                    &opencode_cfg,
                    &cfg.cwd,
                    cfg.include_managed_credentials,
                )) as Arc<dyn LlmProvider>,
            );
        }
        let default_route = cfg.model.provider.clone();
        if !map.contains_key(&default_route) {
            let provider: Arc<dyn LlmProvider> = if is_openai_protocol(&cfg.model) {
                Arc::new(openai::OpenAiProvider::from_model_config(&cfg.model, &cfg.cwd, cfg.include_managed_credentials))
            } else {
                Arc::new(ds.clone())
            };
            map.insert(default_route, provider);
        }
        let settings = load_settings();
        for (name, p) in &settings.providers {
            let mut model_cfg = ModelConfig {
                provider: name.clone(),
                model: cfg.model.model.clone(),
                base_url: p.base_url.clone(),
                api_key: p.api_key.clone(),
                api_key_env: p.api_key_env.clone().unwrap_or_else(|| cfg.model.api_key_env.clone()),
                max_tokens: cfg.model.max_tokens,
                reasoning_effort: cfg.model.reasoning_effort.clone(),
                thinking: cfg.model.thinking,
                protocol: p.protocol.clone(),
            };
            if is_opencode_provider(name) {
                if model_cfg.api_key_env == "DEEPSEEK_API_KEY" {
                    model_cfg.api_key_env = "OPENCODE_API_KEY".to_string();
                }
                model_cfg.apply_provider_defaults();
            }
            let provider: Arc<dyn LlmProvider> = if is_openai_protocol(&model_cfg) {
                Arc::new(openai::OpenAiProvider::from_model_config(&model_cfg, &cfg.cwd, cfg.include_managed_credentials))
            } else {
                Arc::new(deepseek::DeepSeekProvider::from_model_config(
                    &model_cfg,
                    &cfg.cwd,
                    cfg.include_managed_credentials,
                ))
            };
            map.insert(name.clone(), provider);
        }
    }

    pub fn register(&self, provider: Arc<dyn LlmProvider>) {
        self.providers
            .write()
            .unwrap()
            .insert(provider.name().to_string(), provider);
    }

    pub fn provider_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.providers.read().unwrap().keys().cloned().collect();
        names.sort();
        names
    }

    pub fn get_provider(&self, provider: &str) -> Option<Arc<dyn LlmProvider>> {
        self.providers.read().unwrap().get(provider).cloned()
    }

    pub fn resolve_provider(&self, provider: Option<&str>) -> String {
        provider
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.default_provider)
            .to_string()
    }

    /// Validate provider route, model id, and optional effort before a run.
    pub fn validate_route(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(String, String, Option<String>)> {
        let provider = self.resolve_provider(provider);
        if self.get_provider(&provider).is_none() {
            return Err(HarnessError::new(
                "UNKNOWN_PROVIDER",
                format!("model provider \"{provider}\" is not registered"),
            ));
        }
        let model = model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(&self.default_model)
            .to_string();
        if model.is_empty() {
            return Err(HarnessError::new("UNKNOWN_MODEL", "model id must not be empty"));
        }
        if let Some(e) = effort {
            if !matches!(e, "off" | "low" | "high" | "max") {
                return Err(HarnessError::new(
                    "UNSUPPORTED_REASONING_EFFORT",
                    format!("reasoning effort \"{e}\" is not supported; expected off, low, high, or max"),
                ));
            }
        }
        Ok((provider, model, effort.map(str::to_string)))
    }

    /// Build a request applying router defaults for model/effort/max tokens.
    pub fn prepare_request(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        messages: Vec<Message>,
        tools: Vec<ToolSchema>,
        session_id: Option<String>,
        purpose: Option<String>,
        max_tokens: Option<u64>,
    ) -> Result<GenerateRequest> {
        let provider = self.resolve_provider(provider);
        let model = model.unwrap_or(&self.default_model).to_string();
        Ok(GenerateRequest {
            provider,
            model,
            messages,
            system: None,
            tools,
            temperature: None,
            max_tokens: max_tokens.or(Some(self.max_tokens)),
            reasoning_effort: effort.map(str::to_string).or_else(|| Some(self.reasoning_effort.clone())),
            thinking: self.thinking,
            session_id,
            purpose,
            cancel: CancelToken::new(),
        })
    }

    pub async fn stream(&self, req: GenerateRequest) -> Result<ChunkStream> {
        let provider = self.get_provider(&req.provider).ok_or_else(|| {
            HarnessError::new(
                "UNKNOWN_PROVIDER",
                format!("model provider \"{}\" is not registered", req.provider),
            )
        })?;
        provider.stream(req).await
    }

    /// Convenience non-streaming collection returning assistant content blocks
    /// and usage; used for title generation, compaction, and one-shot helpers.
    pub async fn complete(&self, req: GenerateRequest) -> Result<(Vec<ContentBlock>, Option<dsh_core::TokenUsage>)> {
        use futures::StreamExt;
        let mut stream = self.stream(req).await?;
        let mut blocks: Vec<ContentBlock> = Vec::new();
        let mut usage = None;
        while let Some(item) = stream.next().await {
            match item? {
                StreamChunk::BlockStart { index, block_type } => {
                    while blocks.len() <= index {
                        blocks.push(ContentBlock::Unknown);
                    }
                    blocks[index] = match block_type.as_str() {
                        "text" => ContentBlock::text(""),
                        "reasoning" => ContentBlock::reasoning(""),
                        "tool-call" => ContentBlock::tool_call("", "", ""),
                        _ => ContentBlock::Unknown,
                    };
                }
                StreamChunk::TextDelta { index, text } => {
                    if let Some(ContentBlock::Text { text: t }) = blocks.get_mut(index) {
                        t.push_str(&text);
                    }
                }
                StreamChunk::ReasoningDelta { index, text } => {
                    if let Some(ContentBlock::Reasoning { text: t }) = blocks.get_mut(index) {
                        t.push_str(&text);
                    }
                }
                StreamChunk::ToolCallDelta { index, id, name, arguments_delta } => {
                    if let Some(ContentBlock::ToolCall { id: bid, name: bname, arguments }) =
                        blocks.get_mut(index)
                    {
                        if !id.is_empty() {
                            *bid = id;
                        }
                        if let Some(n) = name {
                            *bname = n;
                        }
                        arguments.push_str(&arguments_delta);
                    }
                }
                StreamChunk::BlockEnd { index, block } => {
                    while blocks.len() <= index {
                        blocks.push(ContentBlock::Unknown);
                    }
                    blocks[index] = block;
                }
                StreamChunk::Usage { usage: u } => usage = Some(u),
                StreamChunk::Finish { reason, .. } => {
                    if let dsh_core::FinishReason::Error { failure } = reason {
                        return Err(HarnessError::new(failure.code, failure.message));
                    }
                    if let dsh_core::FinishReason::Aborted { failure } = reason {
                        return Err(HarnessError::new(failure.code, failure.message));
                    }
                }
            }
        }
        blocks.retain(|b| !matches!(b, ContentBlock::Unknown));
        Ok((blocks, usage))
    }

    pub async fn list_models(&self, provider: Option<&str>) -> Result<Vec<ModelInfo>> {
        let provider_name = self.resolve_provider(provider);
        let provider = self.get_provider(&provider_name).ok_or_else(|| {
            HarnessError::new("UNKNOWN_PROVIDER", format!("provider \"{provider_name}\" is not registered"))
        })?;
        provider.list_models().await
    }
}

fn is_openai_protocol(cfg: &ModelConfig) -> bool {
    if let Some(p) = &cfg.protocol {
        return p == "openai" || p == "openai-compatible";
    }
    if is_opencode_provider(&cfg.provider) {
        return true;
    }
    let provider = cfg.provider.to_ascii_lowercase();
    provider.contains("openai") || provider.contains("openrouter") || provider.contains("ollama")
}

/// Load a settings document and update router defaults where applicable.
pub fn apply_settings_to_router(router: &Arc<LlmRouter>, cfg: &mut RuntimeConfig) {
    let settings: Settings = load_settings();
    if let Some(m) = settings.model {
        if let Some(p) = m.provider {
            cfg.model.provider = p;
        }
        if let Some(mo) = m.model {
            cfg.model.model = mo;
        }
        if let Some(e) = m.reasoning_effort {
            cfg.model.reasoning_effort = e;
        }
        if let Some(t) = m.max_tokens {
            cfg.model.max_tokens = t;
        }
    }
    router.reload(cfg);
}
