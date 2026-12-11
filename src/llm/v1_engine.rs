use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static V1_COUNTER: AtomicUsize = AtomicUsize::new(1);

pub fn generate_v1_uuid(prefix: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = V1_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{}-{:x}-{:x}", prefix, now, count)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct V1ToolCallFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct V1ToolCall {
    #[serde(default = "default_tool_call_id")]
    pub id: String,
    #[serde(default = "default_function_type", rename = "type")]
    pub call_type: String,
    pub function: V1ToolCallFunction,
    #[serde(default, alias = "thought_signature", alias = "thoughtSignature")]
    pub thought_signature: Option<String>,
    #[serde(default)]
    pub extra_content: Option<serde_json::Value>,
    #[serde(default)]
    pub provider_specific_fields: Option<serde_json::Value>,
}

fn default_tool_call_id() -> String {
    format!("call_{}", generate_v1_uuid("tc"))
}

fn default_function_type() -> String {
    "function".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct V1Message {
    pub role: String,
    #[serde(default)]
    pub content: Option<serde_json::Value>,
    #[serde(default)]
    pub tool_calls: Option<Vec<V1ToolCall>>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, alias = "thought_signature", alias = "thoughtSignature")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct V1ChatRequest {
    pub model: String,
    pub messages: Vec<V1Message>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub tools: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub tool_choice: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub enum V1StreamEvent {
    ContentDelta(String),
    ThoughtDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    KeepAlive,
    Finish {
        finish_reason: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1Usage {
    /// Total input/prompt tokens (including cached tokens when known).
    #[serde(default)]
    pub input_tokens: usize,
    /// Input tokens served directly from provider prompt cache.
    #[serde(default)]
    pub cache_read_tokens: usize,
    /// Input tokens written into provider prompt cache (e.g. Anthropic cache creation).
    #[serde(default)]
    pub cache_creation_tokens: usize,
    /// Total output/completion tokens (including thinking/reasoning tokens).
    #[serde(default)]
    pub output_tokens: usize,
}

impl V1Usage {
    /// True when at least one usage counter was reported by the upstream provider.
    pub fn has_any(&self) -> bool {
        self.input_tokens > 0
            || self.cache_read_tokens > 0
            || self.cache_creation_tokens > 0
            || self.output_tokens > 0
    }

    /// Input tokens not served from cache (the uncached portion billed at full/write rate).
    pub fn uncached_input_tokens(&self) -> usize {
        self.input_tokens.saturating_sub(self.cache_read_tokens)
    }

    /// Merges a later streaming usage snapshot into this accumulator.
    /// Providers emit either cumulative snapshots (Gemini/OpenAI) or split start/delta
    /// events (Anthropic), so keeping the maximum non-zero value for each counter handles both.
    pub fn merge(&mut self, other: &V1Usage) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(other.cache_read_tokens);
        self.cache_creation_tokens = self.cache_creation_tokens.max(other.cache_creation_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct V1Response {
    pub content: String,
    pub tool_calls: Option<Vec<V1ToolCall>>,
    pub finish_reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<V1Usage>,
}

/// Helper function to extract text content from OpenAI message content
pub fn extract_text_content(val: &Option<serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => {
            let mut res = String::new();
            for item in arr {
                if let Some(txt) = item.get("text").and_then(|t| t.as_str()) {
                    res.push_str(txt);
                }
            }
            res
        }
        _ => String::new(),
    }
}

/// Sanitize function name to conform to common tool calling standards
pub fn sanitize_function_name(name: &str) -> String {
    if name.is_empty() {
        return "_unknown".to_string();
    }
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ':' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();

    if let Some(first) = s.chars().next()
        && !first.is_ascii_alphabetic()
        && first != '_'
    {
        s.insert(0, '_');
    }

    if s.len() > 64 {
        s.truncate(64);
    }
    s
}
