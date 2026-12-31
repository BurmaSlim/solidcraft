//! Contract and result types for `parameters.all_designs` in `cmd/component_link_all_designs.rs`: every parameter in the tree of
//! design files this design links, once per placement, read from the files without building anything.
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use super::component_link::{ComponentRef, component_key};

fn component<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ComponentRef>, D::Error> {
    component_key(d, "component")
}

/// List every number user parameter of this design and of every design file it links, at every level, once per placement, with where
/// it is passed and where a design keeps its own value. Reads the files; writes none, changes nothing and builds nothing.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AllDesignsParams {
    /// Only rows whose name holds this text, case ignored.
    #[serde(default)]
    pub filter: Option<String>,
    /// Only rows passed to a placement below, or set by a link.
    #[serde(default)]
    pub passed_only: Option<bool>,
    /// Only rows defined in, or passed to, this linked component of this design (by id or name) or a placement below it.
    #[serde(default, deserialize_with = "component")]
    #[schemars(with = "Option<ComponentRef>")]
    pub component: Option<ComponentRef>,
}

/// What `parameters.all_designs` returns. Places are indices into `files` and `placements`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AllDesignsResult {
    /// Each design file, once: the first is this design (`null` when it has no file).
    pub files: Vec<Option<String>>,
    /// Each placement, a parent before its children, in chain order: the first is this design.
    pub placements: Vec<Placement>,
    /// One row per parameter at its defining placement, and one per placement that can't be read, by placement and then name.
    pub rows: Vec<ParameterRow>,
    /// The tree or the list was cut off at a limit, which `why` says.
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// A placement: a linked component of the design at its parent placement.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Placement {
    /// The placement that holds it; `null`: this design.
    pub parent: Option<usize>,
    /// The component, by its id in the parent's design; `null`: this design.
    pub component: Option<u64>,
    pub name: Option<String>,
    /// The design file it places; `null`: none is read (this design's own file, or one with no file).
    pub file: Option<usize>,
    pub state: State,
}

/// What is known of a placement or a row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// As the model shows it.
    #[default]
    Current,
    /// The file (or one above it) differs from the bytes the design above last read, or that design kept no record of them, or kept the
    /// bodies an edit could not drive: the model shows the old ones.
    ChangedSinceRead,
    Missing,
    /// It can't be read, or is refused before it is read.
    Unreadable,
    /// It links back to a design above it.
    Loop,
    /// Deeper than linked designs drive each other.
    TooDeep,
    /// Its value is known only once it is built (it reads a dimension a sketch measures), its expression doesn't work out, or the link's
    /// values can't be worked out.
    NotWorkedOut,
    /// Past a limit of the listing.
    Truncated,
}

/// A parameter at its defining placement, or a placement that can't be read (`name` `null`).
#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct ParameterRow {
    pub name: Option<String>,
    /// mm for a length, degrees for an angle; `null` when it is not worked out.
    pub value: Option<f64>,
    /// The value in its own unit.
    pub display_value: Option<f64>,
    pub unit: String,
    /// Its expression in its design.
    pub expression: String,
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub defined_in: usize,
    /// The link that gives it its value: by an expression, or a plain value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_by: Option<SetBy>,
    /// The placements below that take it by name, through every level where each takes it by name.
    pub passed_to: Vec<usize>,
    /// The placements below that have a parameter of the name but keep their own value.
    pub kept_own_in: Vec<KeptOwn>,
    /// How many features use it in each design that defines or receives it.
    pub used_by: Vec<UsedBy>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SetBy {
    /// The placement whose design holds the link.
    pub placement: usize,
    pub expression: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct KeptOwn {
    pub placement: usize,
    pub why: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct UsedBy {
    pub file: usize,
    pub features: usize,
}
