use crate::TagId;

/// Dense one-based preorder ID. The subtree occupies the half-open range from id to subtree_end_exclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct GameplayTagSpec {
    pub id: TagId,
    pub path: String,
    pub parent: Option<TagId>,
    pub subtree_end_exclusive: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TagQuery {
    Has(TagId),
    Exact(TagId),
    All(Vec<TagQuery>),
    Any(Vec<TagQuery>),
    None(Vec<TagQuery>),
}
