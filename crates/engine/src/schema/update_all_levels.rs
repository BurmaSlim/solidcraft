//! Contract and result types for `assembly.update_all_levels` (`cmd/update_all_levels.rs`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::component_link::{ComponentRef, LinkFailure, component};

/// Bring this design up to date through every level of its links: each design below it that links
/// other designs is updated and saved, deepest first, then this design's own links are updated as
/// `component.update_links` does, as one undo step. With `dry_run` (the default) nothing is written
/// and nothing changes: the reply says which designs would be saved, and why.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct UpdateAllLevelsParams {
    /// One linked component, by id or name: only its link and the designs below it. Every link
    /// when left out.
    #[serde(default, deserialize_with = "component", skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ComponentRef")]
    pub component: Option<ComponentRef>,
    /// Read and evaluate every level and write nothing. Each design is evaluated against the
    /// designs it links as they are on disk. Default true: give false to update and save them.
    #[serde(default)]
    pub dry_run: Option<bool>,
}

/// What became of a design below this one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LevelStatus {
    /// A dry run: it would be updated and saved.
    Planned,
    /// It was updated and saved.
    Saved,
    /// Nothing it links changed: it was not written.
    #[default]
    Unchanged,
    /// Not updated, because a design below it was not.
    HeldBack,
    /// Not touched: it is open elsewhere, in a loop of links, or changed since the preview.
    LeftOut,
    /// It could not be updated whole, so it was not saved.
    Failed,
    /// Cancelled before it was saved.
    Cancelled,
}

/// A design below this one that links other designs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, JsonSchema)]
pub struct LevelStep {
    /// The design, as an absolute path.
    pub path: String,
    /// The components from this design to it, as `range_box / housing`.
    pub chain: String,
    /// How many other places link it.
    pub others: usize,
    /// Levels below this design, by the shortest chain.
    pub depth: u32,
    pub status: LevelStatus,
    /// Why it has this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Its linked components whose bodies changed, by name.
    pub updated: Vec<String>,
    /// Its linked components read whose bodies did not change, by name.
    pub unchanged: Vec<String>,
    /// What updating it noticed: joints that no longer solve, a signature the save ends.
    pub warnings: Vec<String>,
}

/// What updating this design's own links did.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct ThisDesign {
    /// The components whose bodies changed, by name.
    pub updated: Vec<String>,
    /// The components read whose bodies did not change, by name.
    pub unchanged: Vec<String>,
    /// The links that could not be read.
    pub failed: Vec<LinkFailure>,
}

/// What `assembly.update_all_levels` returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct UpdateAllLevelsResult {
    /// Nothing was written.
    pub dry_run: bool,
    /// The designs below this one that link other designs, each once, after every design it links.
    pub steps: Vec<LevelStep>,
    /// This design's own links, updated after the saves; empty on a dry run or after a cancel.
    pub this_design: ThisDesign,
    /// How many designs were saved.
    pub saved: usize,
    /// It was cancelled: the designs saved before that stay saved.
    pub cancelled: bool,
    /// What the run noticed about this design.
    pub warnings: Vec<String>,
    /// In the warn parameter-check mode: what the call's parameters got wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub param_warnings: Vec<String>,
}
