//! Model catalog: live OpenCode Go `/inference/go/v1/models`, disk cache,
//! embedded fallback and static provider defaults.

use crate::types::{Model, Protocol};
use crate::ProviderError;
use chrono::Utc;
use serde_json::Value;
use std::fs;
use std::path::Path;

/// Catalog freshness window before refetching Go models.
pub const CATALOG_TTL_SECONDS: i64 = 3600;

/// Resolved model catalog plus non-fatal warnings (for example stale cache use).
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    /// All known models, Go first.
    pub models: Vec<Model>,
    /// Warnings to show once on stderr / status.
    pub warnings: Vec<String>,
}

impl Catalog {
    /// Find a model by `provider/model-id`.
    pub fn find(&self, provider: &str, id: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.provider == provider && m.id == id)
    }

    /// Resolve a `provider/model` reference, allowing a bare Go model id.
    pub fn resolve(&self, reference: &str) -> Option<&Model> {
        let reference = reference.trim();
        if let Some((provider, id)) = reference.split_once('/') {
            if let Some(model) = self.find(provider, id) {
                return Some(model);
            }
        }
        // Bare model id: prefer OpenCode Go, then any unique matching id.
        if let Some(model) = self.find("opencode-go", reference) {
            return Some(model);
        }
        self.models.iter().find(|m| m.id == reference)
    }

    /// Models belonging to one provider, preserving catalog order.
    pub fn provider(&self, provider: &str) -> Vec<&Model> {
        self.models.iter().filter(|m| m.provider == provider).collect()
    }

    /// Provider ids in first-seen order.
    pub fn providers(&self) -> Vec<String> {
        let mut seen = Vec::new();
        for model in &self.models {
            if !seen.contains(&model.provider) {
                seen.push(model.provider.clone());
            }
        }
        seen
    }
}

/// Parse the Go `/v1/models` response into our model records.
///
/// The caller supplies the Go root (`https://opencode.ai/inference/go` or a
/// test override); protocol base URLs are derived from it so a configurable
/// base never leaks the production host into tests or self-hosted gateways.
pub fn parse_go_catalog(value: &Value, go_base: &str) -> Vec<Model> {
    let root = go_base.trim_end_matches('/');
    let mut models = Vec::new();
    let Some(data) = value.get("data").and_then(Value::as_array) else {
        return models;
    };
    for item in data {
        let Some(id) = item.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let api = item.get("api").and_then(Value::as_object);
        let recommended = item.get("recommended_api").and_then(Value::as_str);
        let Some(protocol) = choose_protocol(recommended, api) else {
            // Decision, embedding and other non-chat models are intentionally skipped.
            continue;
        };
        let name = item.get("name").and_then(Value::as_str).unwrap_or(id).to_string();
        let capabilities = item.get("capabilities");
        let tools = capabilities
            .and_then(|c| c.pointer("/tools/supported"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let reasoning = capabilities
            .and_then(|c| c.pointer("/reasoning/supported"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reasoning_efforts = capabilities
            .and_then(|c| c.pointer("/reasoning/effort"))
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let input_modalities = item
            .pointer("/modalities/input")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_else(|| vec!["text".to_string()]);
        let context_limit = item
            .pointer("/limit/context")
            .and_then(Value::as_u64)
            .unwrap_or(128_000);
        let output_limit = item
            .pointer("/limit/output")
            .and_then(Value::as_u64)
            .unwrap_or(16_384);
        let cost_input = item.pointer("/cost/text/input/price").and_then(Value::as_f64);
        let cost_output = item.pointer("/cost/text/output/price").and_then(Value::as_f64);
        let cost_cache_read = item
            .pointer("/cost/text/input/cache/read")
            .and_then(Value::as_f64);
        models.push(Model {
            provider: "opencode-go".to_string(),
            id: id.to_string(),
            name,
            protocol,
            base_url: format!("{root}{}", protocol.go_base_suffix()),
            context_limit,
            output_limit,
            tools,
            reasoning,
            reasoning_efforts,
            input_modalities,
            cost_input,
            cost_output,
            cost_cache_read,
        });
    }
    models
}

fn choose_protocol(
    recommended: Option<&str>,
    api: Option<&serde_json::Map<String, Value>>,
) -> Option<Protocol> {
    let api = api?;
    if let Some(rec) = recommended {
        if let Some(protocol) = Protocol::parse(rec) {
            return Some(protocol);
        }
        // Newer Go models may recommend `interactions` while still exposing
        // `generate-content`; prefer generate-content when available.
        if matches!(rec, "interactions" | "generate-content") && api.contains_key("generate-content") {
            return Some(Protocol::GenerateContent);
        }
        if matches!(rec, "systemone" | "embeddings" | "images" | "audio") {
            return None;
        }
    }
    for key in ["chat-completions", "responses", "messages", "generate-content"] {
        if api.contains_key(key) {
            return Protocol::parse(key);
        }
    }
    None
}

/// Minimal Go catalog used when there is no network and no cache.
pub fn fallback_go_catalog(go_base: &str) -> Vec<Model> {
    let root = go_base.trim_end_matches('/');
    // Tuple row: id, display name, protocol, context, output, tools, reasoning efforts.
    #[allow(clippy::type_complexity)]
    let specs: [(&str, &str, Protocol, u64, u64, bool, &[&str]); 5] = [
        (
            "deepseek-v4.1-flash",
            "DeepSeek V4.1 Flash 1214",
            Protocol::ChatCompletions,
            1_000_000,
            384_000,
            true,
            &["low", "high", "max"],
        ),
        (
            "kimi-k3",
            "Kimi K3",
            Protocol::ChatCompletions,
            256_000,
            64_000,
            true,
            &["low", "high"],
        ),
        (
            "grok-4.7",
            "Grok 4.7",
            Protocol::Responses,
            256_000,
            64_000,
            true,
            &["low", "high"],
        ),
        (
            "claude-haiku-5-5",
            "Claude Haiku 5.5",
            Protocol::Messages,
            200_000,
            64_000,
            true,
            &["low", "high"],
        ),
        (
            "gemini-4-argon",
            "Gemini 4 Argon",
            Protocol::GenerateContent,
            1_000_000,
            65_536,
            true,
            &[],
        ),
    ];
    specs
        .into_iter()
        .map(|(id, name, protocol, context, output, tools, efforts)| Model {
            provider: "opencode-go".to_string(),
            id: id.to_string(),
            name: name.to_string(),
            protocol,
            base_url: format!("{root}{}", protocol.go_base_suffix()),
            context_limit: context,
            output_limit: output,
            tools,
            reasoning: !efforts.is_empty(),
            reasoning_efforts: efforts.iter().map(|s| s.to_string()).collect(),
            input_modalities: vec!["text".to_string()],
            cost_input: None,
            cost_output: None,
            cost_cache_read: None,
        })
        .collect()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CatalogCache {
    fetched_at: i64,
    data: Value,
}

/// Load the Go catalog, using a fresh cache, then network, then stale cache/fallback.
pub async fn load_go_catalog(
    go_base: &str,
    cache_path: &Path,
    refresh: bool,
    fetch: impl std::future::Future<Output = Result<Value, ProviderError>>,
) -> (Vec<Model>, Vec<String>) {
    let mut warnings = Vec::new();
    let cached: Option<(i64, Value)> = fs::read_to_string(cache_path)
        .ok()
        .and_then(|text| serde_json::from_str::<CatalogCache>(&text).ok())
        .map(|cache| (cache.fetched_at, cache.data));
    if let Some((fetched_at, data)) = &cached {
        if !refresh && Utc::now().timestamp() - *fetched_at < CATALOG_TTL_SECONDS {
            let models = parse_go_catalog(data, go_base);
            if !models.is_empty() {
                return (models, warnings);
            }
        }
    }
    match fetch.await {
        Ok(data) => {
            let models = parse_go_catalog(&data, go_base);
            if models.is_empty() {
                warnings.push("Go model catalog was empty; using fallback catalog".into());
            } else {
                let cache = CatalogCache {
                    fetched_at: Utc::now().timestamp(),
                    data,
                };
                if let Some(parent) = cache_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Ok(json) = serde_json::to_vec(&cache) {
                    let tmp = cache_path.with_extension(format!("json.tmp-{}", std::process::id()));
                    if fs::write(&tmp, json).is_ok() {
                        let _ = fs::rename(&tmp, cache_path);
                    }
                }
                return (models, warnings);
            }
        }
        Err(error) => warnings.push(format!("could not refresh Go model catalog: {error}")),
    }
    if let Some((_, data)) = cached {
        let models = parse_go_catalog(&data, go_base);
        if !models.is_empty() {
            warnings.push("using cached Go model catalog".into());
            return (models, warnings);
        }
    }
    warnings.push("using embedded fallback Go model catalog".into());
    (fallback_go_catalog(go_base), warnings)
}

#[allow(clippy::too_many_arguments)]
fn static_model(
    provider: &str,
    id: &str,
    name: &str,
    protocol: Protocol,
    base_url: &str,
    context_limit: u64,
    output_limit: u64,
    reasoning: bool,
) -> Model {
    Model {
        provider: provider.to_string(),
        id: id.to_string(),
        name: name.to_string(),
        protocol,
        base_url: base_url.to_string(),
        context_limit,
        output_limit,
        tools: true,
        reasoning,
        reasoning_efforts: if reasoning {
            vec!["low".into(), "medium".into(), "high".into()]
        } else {
            Vec::new()
        },
        input_modalities: vec!["text".into()],
        cost_input: None,
        cost_output: None,
        cost_cache_read: None,
    }
}

/// Default base URLs for direct providers.
pub fn default_provider_base(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("https://api.openai.com/v1"),
        "anthropic" => Some("https://api.anthropic.com/v1"),
        "google" => Some("https://generativelanguage.googleapis.com/v1beta"),
        "openrouter" => Some("https://openrouter.ai/api/v1"),
        _ => None,
    }
}

/// Built-in direct-provider defaults plus custom models from `ocr`/`opencode.json`.
pub fn static_models(config: &ocr_config::Config) -> Vec<Model> {
    let mut models = Vec::new();
    let disabled = |id: &str| config.provider.get(id).and_then(|p| p.disabled).unwrap_or(false);
    let base_for = |id: &str| -> Option<String> {
        config
            .provider
            .get(id)
            .and_then(|p| p.effective_base_url())
            .map(str::to_string)
            .or_else(|| default_provider_base(id).map(str::to_string))
    };
    let custom_defined = |id: &str| {
        config
            .provider
            .get(id)
            .map(|p| !p.models.is_empty())
            .unwrap_or(false)
    };

    if !disabled("openai") && !custom_defined("openai") {
        if let Some(base) = base_for("openai") {
            for (id, name, ctx, out, reason) in [
                ("gpt-4.1", "GPT-4.1", 1_047_576, 32_768, false),
                ("gpt-4.1-mini", "GPT-4.1 mini", 1_047_576, 32_768, false),
                ("o3", "o3", 200_000, 100_000, true),
                ("o4-mini", "o4-mini", 200_000, 100_000, true),
            ] {
                models.push(static_model(
                    "openai",
                    id,
                    name,
                    Protocol::Responses,
                    &base,
                    ctx,
                    out,
                    reason,
                ));
            }
        }
    }
    if !disabled("anthropic") && !custom_defined("anthropic") {
        if let Some(base) = base_for("anthropic") {
            for (id, name, ctx, out) in [
                ("claude-sonnet-4-5", "Claude Sonnet 4.5", 200_000, 64_000),
                ("claude-haiku-4-5", "Claude Haiku 4.5", 200_000, 64_000),
                ("claude-opus-4-1", "Claude Opus 4.1", 200_000, 32_000),
            ] {
                models.push(static_model(
                    "anthropic",
                    id,
                    name,
                    Protocol::Messages,
                    &base,
                    ctx,
                    out,
                    true,
                ));
            }
        }
    }
    if !disabled("google") && !custom_defined("google") {
        if let Some(base) = base_for("google") {
            for (id, name, ctx, out) in [
                ("gemini-2.5-pro", "Gemini 2.5 Pro", 1_048_576, 65_536),
                ("gemini-2.5-flash", "Gemini 2.5 Flash", 1_048_576, 65_536),
            ] {
                models.push(static_model(
                    "google",
                    id,
                    name,
                    Protocol::GenerateContent,
                    &base,
                    ctx,
                    out,
                    true,
                ));
            }
        }
    }
    if !disabled("openrouter") && !custom_defined("openrouter") {
        if let Some(base) = base_for("openrouter") {
            for (id, name, ctx) in [
                ("openai/gpt-4.1-mini", "GPT-4.1 mini (OpenRouter)", 1_047_576),
                (
                    "anthropic/claude-sonnet-4.5",
                    "Claude Sonnet 4.5 (OpenRouter)",
                    200_000,
                ),
            ] {
                models.push(static_model(
                    "openrouter",
                    id,
                    name,
                    Protocol::ChatCompletions,
                    &base,
                    ctx,
                    16_384,
                    false,
                ));
            }
        }
    }

    // Inline provider.<id>.models entries. These may extend or replace defaults.
    for (provider, cfg) in &config.provider {
        if provider == "opencode-go" || cfg.disabled.unwrap_or(false) {
            continue;
        }
        if cfg.models.is_empty() {
            continue;
        }
        let Some(base) = base_for(provider) else { continue };
        for (id, custom) in &cfg.models {
            let protocol = custom
                .protocol
                .as_deref()
                .and_then(Protocol::parse)
                .or_else(|| cfg.protocol.as_deref().and_then(Protocol::parse))
                .or_else(|| default_provider_base(provider).map(|_| default_protocol_for(provider)))
                .unwrap_or(Protocol::ChatCompletions);
            models.push(Model {
                provider: provider.clone(),
                id: id.clone(),
                name: custom.name.clone().unwrap_or_else(|| id.clone()),
                protocol,
                base_url: base.clone(),
                context_limit: custom.context.unwrap_or(128_000),
                output_limit: custom.output.unwrap_or(16_384),
                tools: custom.tools.unwrap_or(true),
                reasoning: custom.reasoning.unwrap_or(false),
                reasoning_efforts: Vec::new(),
                input_modalities: vec!["text".into()],
                cost_input: None,
                cost_output: None,
                cost_cache_read: None,
            });
        }
    }
    models
}

fn default_protocol_for(provider: &str) -> Protocol {
    match provider {
        "openai" => Protocol::Responses,
        "anthropic" => Protocol::Messages,
        "google" => Protocol::GenerateContent,
        _ => Protocol::ChatCompletions,
    }
}

/// Parse an OpenAI-compatible `/models` list (used for future provider discovery/tests).
pub fn parse_openai_model_list(value: &Value) -> Vec<String> {
    value
        .get("data")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_live_go_fixture_and_maps_all_four_protocols() {
        let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/go_models.json")).unwrap();
        let models = parse_go_catalog(&fixture, "https://go.test/root/");
        let find = |id: &str| {
            models
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
        };
        assert_eq!(find("deepseek-v4.1-flash").protocol, Protocol::ChatCompletions);
        assert_eq!(
            find("deepseek-v4.1-flash").base_url,
            "https://go.test/root/openai/v1"
        );
        assert_eq!(find("deepseek-v4.1-flash").context_limit, 1_000_000);
        assert_eq!(
            find("deepseek-v4.1-flash").reasoning_efforts,
            vec!["low", "high", "max"]
        );
        assert_eq!(find("grok-4.7").protocol, Protocol::Responses);
        assert_eq!(find("grok-4.7").base_url, "https://go.test/root/openai/v1");
        assert_eq!(find("claude-haiku-5-5").protocol, Protocol::Messages);
        assert_eq!(
            find("claude-haiku-5-5").base_url,
            "https://go.test/root/anthropic/v1"
        );
        assert_eq!(find("gemini-4-argon").protocol, Protocol::GenerateContent);
        assert_eq!(
            find("gemini-4-argon").base_url,
            "https://go.test/root/google/v1beta"
        );
        // Embedding and decision models do not become chat models.
        assert!(!models.iter().any(|m| m.id == "text-embedding-3-small"));
        assert!(!models.iter().any(|m| m.id == "jev-1.14"));
        assert!(
            models.len() >= 30,
            "expected the fixture's chat models, got {}",
            models.len()
        );
        assert!(models.iter().all(|m| m.provider == "opencode-go"));
        assert!(models.iter().all(|m| m.tools));
    }

    #[test]
    fn fallback_has_all_protocols_and_resolves_bare_ids() {
        let mut catalog = Catalog {
            models: fallback_go_catalog("https://go.test/"),
            warnings: vec![],
        };
        catalog.models.push(static_model(
            "anthropic",
            "claude-sonnet-4-5",
            "Claude",
            Protocol::Messages,
            "https://api.anthropic.com/v1",
            200_000,
            64_000,
            true,
        ));
        for protocol in [
            Protocol::ChatCompletions,
            Protocol::Responses,
            Protocol::Messages,
            Protocol::GenerateContent,
        ] {
            assert!(catalog.models.iter().any(|m| m.protocol == protocol));
        }
        assert_eq!(catalog.resolve("kimi-k3").unwrap().provider, "opencode-go");
        assert_eq!(catalog.resolve("opencode-go/grok-4.7").unwrap().id, "grok-4.7");
        assert_eq!(
            catalog.resolve("anthropic/claude-sonnet-4-5").unwrap().provider,
            "anthropic"
        );
        assert!(catalog.resolve("missing/nope").is_none());
        assert_eq!(catalog.providers(), vec!["opencode-go", "anthropic"]);
    }

    #[test]
    fn parses_openai_model_ids() {
        let value = json!({"object": "list", "data": [{"id": "a"}, {"id": "b"}]});
        assert_eq!(parse_openai_model_list(&value), vec!["a", "b"]);
    }
}
