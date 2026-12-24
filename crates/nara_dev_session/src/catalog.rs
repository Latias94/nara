//! Zero-corpus machine contract catalog (`nara find` & `nara explain`).
//!
//! Populated in full by Wave 100B Track 3 (`catalog/*`); this spine defines the stable query
//! contract shared by `nara_cli` and `nara_project` MCP.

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

/// Queries the built-in machine-readable engine contract catalog.
pub fn query_catalog(query: &FindQuery) -> Value {
    let topic = query.topic.unwrap_or(FindTopic::Api);
    json!({
        "topic": topic.as_str(),
        "query": query.query,
        "items": Vec::<Value>::new(),
        "note": "Catalog spine ready; populated by Wave 100B contracts."
    })
}

/// Looks up a human- and agent-readable explanation for a diagnostic code.
pub fn explain_code(code: &str) -> Option<ExplainEntry> {
    let _ = code;
    None
}

/// Lists all documented diagnostic codes known to `nara explain`.
pub fn all_explain_codes() -> Vec<ExplainEntry> {
    Vec::new()
}

/// Stable Rust `syn`-based extractor returning top-level public item names from a Rust source file.
pub fn extract_public_rust_items(source: &str) -> Result<Vec<String>, String> {
    let parsed = syn::parse_file(source).map_err(|error| error.to_string())?;
    let mut items = Vec::new();
    for item in parsed.items {
        match item {
            syn::Item::Struct(s) if matches!(s.vis, syn::Visibility::Public(_)) => {
                items.push(s.ident.to_string());
            }
            syn::Item::Enum(e) if matches!(e.vis, syn::Visibility::Public(_)) => {
                items.push(e.ident.to_string());
            }
            syn::Item::Trait(t) if matches!(t.vis, syn::Visibility::Public(_)) => {
                items.push(t.ident.to_string());
            }
            syn::Item::Fn(f) if matches!(f.vis, syn::Visibility::Public(_)) => {
                items.push(f.sig.ident.to_string());
            }
            syn::Item::Type(t) if matches!(t.vis, syn::Visibility::Public(_)) => {
                items.push(t.ident.to_string());
            }
            syn::Item::Const(c) if matches!(c.vis, syn::Visibility::Public(_)) => {
                items.push(c.ident.to_string());
            }
            _ => {}
        }
    }
    items.sort_unstable();
    items.dedup();
    Ok(items)
}
