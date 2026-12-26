//! Machine contracts shared by the CLI and MCP.

mod actions;
mod api;
mod capabilities;
mod cookbook;
mod explain;
mod fret;
mod shaders;

pub use api::extract_public_rust_items;
pub use explain::{all_explain_codes, explain_code};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindTopic {
    Api,
    Prelude,
    Capabilities,
    ShaderAbi,
    Fret,
    Cookbook,
    Actions,
    Explain,
}

impl FindTopic {
    pub const ALL: [Self; 8] = [
        Self::Api,
        Self::Prelude,
        Self::Capabilities,
        Self::ShaderAbi,
        Self::Fret,
        Self::Cookbook,
        Self::Actions,
        Self::Explain,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Prelude => "prelude",
            Self::Capabilities => "capabilities",
            Self::ShaderAbi => "shader-abi",
            Self::Fret => "fret",
            Self::Cookbook => "cookbook",
            Self::Actions => "actions",
            Self::Explain => "explain",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "api" => Some(Self::Api),
            "prelude" => Some(Self::Prelude),
            "capabilities" | "assets" => Some(Self::Capabilities),
            "shader-abi" | "shader" | "shaders" => Some(Self::ShaderAbi),
            "fret" | "ui" => Some(Self::Fret),
            "cookbook" | "recipes" => Some(Self::Cookbook),
            "actions" => Some(Self::Actions),
            "explain" | "errors" => Some(Self::Explain),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FindQuery {
    pub topic: Option<FindTopic>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainEntry {
    pub code: String,
    pub title: String,
    pub cause: String,
    pub fix: String,
    pub example: String,
    pub doc_ref: String,
}

/// Queries canonical descriptors without reading the caller's project or executing its code.
pub fn query_catalog(query: &FindQuery) -> Value {
    let mut topic = query.topic.unwrap_or(FindTopic::Api);
    let needle = query
        .query
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let collect = |topic: FindTopic| -> Vec<Value> {
        let mut items = match topic {
            FindTopic::Api | FindTopic::Prelude => api::items(topic),
            FindTopic::Capabilities => capabilities::items(),
            FindTopic::ShaderAbi => shaders::items(),
            FindTopic::Fret => fret::items(),
            FindTopic::Cookbook => cookbook::items(),
            FindTopic::Actions => actions::items(),
            FindTopic::Explain => all_explain_codes()
                .into_iter()
                .map(|entry| json!(entry))
                .collect(),
        };
        if !needle.is_empty() {
            if topic == FindTopic::Explain
                && let Some(entry) = explain_code(query.query.as_deref().unwrap_or_default().trim())
            {
                items = vec![json!(entry)];
            } else {
                items.retain(|item| matches_query(item, &needle));
            }
            // Exact identifiers win even when another entry mentions the requested item.
            items.sort_by_key(|item| {
                !["name", "id", "code", "suffix", "role"].iter().any(|key| {
                    item[*key]
                        .as_str()
                        .is_some_and(|value| value.eq_ignore_ascii_case(&needle))
                })
            });
        }
        items
    };
    let mut items = collect(topic);
    if query.topic.is_none() && !needle.is_empty() && items.is_empty() {
        for fallback in [
            FindTopic::Actions,
            FindTopic::Cookbook,
            FindTopic::Capabilities,
            FindTopic::ShaderAbi,
            FindTopic::Fret,
            FindTopic::Explain,
        ] {
            let found = collect(fallback);
            if !found.is_empty() {
                topic = fallback;
                items = found;
                break;
            }
        }
    }
    let total = items.len();
    items.truncate(query.limit.unwrap_or(total));
    json!({"topic":topic.as_str(), "query":query.query, "total":total, "items":items})
}

fn matches_query(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(s) => s.to_ascii_lowercase().contains(needle),
        Value::Array(a) => a.iter().any(|v| matches_query(v, needle)),
        Value::Object(o) => o
            .iter()
            .any(|(k, v)| k.to_ascii_lowercase().contains(needle) || matches_query(v, needle)),
        _ => false,
    }
}
