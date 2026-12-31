//! Contract and result types for `component.write_link_values` in `cmd/component_write_values.rs`: the values the open design passes,
//! written into the design files it links, at every level.
use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use super::component_link::{ComponentRef, component_key};

fn component<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ComponentRef>, D::Error> {
    component_key(d, "component")
}

/// Preview (`dry_run: true`), or write (`preview`), the values this design passes into the design files it links, and those they pass
/// into the files they link, at every level. Each file is saved as `file.save` saves it, keeping the version it replaces as `<file>.bak`,
/// before the files that link it; each of those is saved holding it as it is saved. Undo in this design does not take a file back.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(deny_unknown_fields, extend("anyOf" = [{"required": ["dry_run"]}, {"required": ["preview"]}]))]
pub struct WriteLinkValuesParams {
    /// Only the file this linked component links, and every file below it, by id or name. Every placement of a chosen file still counts,
    /// whoever holds it. Left out: every file.
    #[serde(default, deserialize_with = "component")]
    #[schemars(with = "Option<ComponentRef>")]
    pub component: Option<ComponentRef>,
    /// Only these files, as this design links them or as whole paths: any file read at any level. Left out: every file.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// Only work out what would be written: the rows, and the `preview` token that writes them.
    #[serde(default)]
    pub dry_run: Option<bool>,
    /// Where a file's placements ask for different values, the side to write: at most one per file, each naming one placement of
    /// it. Every parameter they disagree on takes the values of that placement's side; the others are written as without a choice. A
    /// choice for a file whose placements agree, or that names no placement on a side, is refused and nothing is prepared on.
    #[serde(default)]
    pub choices: Option<Vec<WriteChoice>>,
    /// The token a dry run with the same `component`, `files` and `choices` returned. The write prepares again and writes nothing when the token is
    /// not the one it gets now (its reply is then the new preview).
    #[serde(default)]
    pub preview: Option<String>,
}

/// A side chosen for a file: the side its placement `component`, held in `in` (left out: this design), is on.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct WriteChoice {
    /// The file, as a row gives it or as this design links it.
    pub file: String,
    /// The file of the design that holds the placement, as a row's placement gives it; left out: this design.
    #[serde(rename = "in", default)]
    pub held_in: Option<String>,
    /// The linked component, by its id in that design.
    pub component: u64,
}

/// What `component.write_link_values` returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WriteLinkValuesResult {
    /// The token of these rows, which a write sends back; none when it was stopped before they were worked out.
    pub preview: Option<String>,
    /// Whether a write was carried out (each file then ends as its row says).
    pub committed: bool,
    /// One row per file a link passes values to, or that holds a record of a file with a row: every file that links another before it,
    /// then in path order.
    pub files: Vec<WriteFileRow>,
    /// Why nothing was written, when a write was asked for and `committed` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// In the warn parameter-check mode: what the call's parameters got wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub param_warnings: Vec<String>,
}

/// One design file this design links at some level, with every placement of it.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct WriteFileRow {
    /// The file.
    pub path: String,
    /// Each linked component that links it, in this design or in a file, and the values it passes.
    pub placements: Vec<WritePlacement>,
    pub state: WriteState,
    /// Each value written, as the file holds it and as it is passed (`ready` and `saved`).
    pub changes: Vec<WriteChange>,
    /// The files written whose record in this one the write brings up to date (`ready` and `saved`): a file with no value of its own to
    /// write is written for these alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<String>,
    /// Why it is left out (`left_out`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<WriteReason>,
    /// The reason said, or the message of a failed save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The version a save replaced (`saved`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    /// The design is open in another tab, which the window gave this call: it is read from that tab and its values are set there, as
    /// one undo step, not saved. Its file and its backup stay as they are; it has no `backup` and no `records`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tab: bool,
    /// Where its placements ask for different values and nothing before `conflict` stops it: each side, one of which `choices` may
    /// name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sides: Vec<WriteSide>,
    /// The side chosen (by its place in `sides`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen: Option<usize>,
    /// With a choice: the placements that ask the parameters in question for something else, which the file will not hold, each with what
    /// it asks of them. They keep their "values differ" mark.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub still_differ: Vec<WritePlacement>,
}

/// The placements of a file that ask the same of each parameter its placements disagree on.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct WriteSide {
    /// What they ask of each of those parameters; one they ask nothing of is absent.
    pub values: BTreeMap<String, String>,
    /// Them, by their place in the row's `placements`.
    pub placements: Vec<usize>,
}

/// A linked component that links a file, and what it passes.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct WritePlacement {
    pub component: u64,
    pub name: String,
    /// The file of the design that holds it; none: this design.
    #[serde(rename = "in", default, skip_serializing_if = "Option::is_none")]
    pub held_in: Option<String>,
    /// The values it passes, by parameter name, each as text in the parameter's unit.
    pub values: BTreeMap<String, String>,
}

/// A value written: the file's own (none when it has none that can be read) and the one passed.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct WriteChange {
    pub name: String,
    pub old: Option<String>,
    pub new: String,
}

/// What a file is, or became.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteState {
    /// Its values change and nothing stops it.
    Ready,
    /// Every value already agrees.
    Unchanged,
    /// Nothing is written to it (`reason`).
    LeftOut,
    /// Written.
    Saved,
    /// A tab whose values were set in it, not saved.
    ChangedInTab,
    /// Its save failed, or its tab changed during the write and did not take its values (`detail`).
    Failed,
    /// Cancel came before it.
    Cancelled,
}

/// Why a file is left out, in the order the first one is said.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteReason {
    /// It cannot be read.
    Unreadable,
    /// A link to it kept its bodies: what it passes now is not what its bodies have; or it is in a loop of links, or deeper than linked
    /// designs drive each other.
    KeptBodies,
    /// It changed since the link read it, or the link has no record of what it read: Update Links first.
    NotAsRead,
    /// It is reached through a symbolic link, or linked by a name that is not its own resolved path.
    NamedOtherwise,
    /// A newer SolidCraft saved it with something this version keeps but cannot read.
    Newer,
    /// It is signed: not written yet.
    Signed,
    /// It or its backup is open in a tab that this call can't write (none given, read-only, moves not yet captured, open twice, being
    /// changed there), or its backup is a file that this design or another file read here links.
    OpenInTab,
    /// A link to it selects a configuration.
    Configuration,
    /// A design open in a tab holds a record of it (`detail` names it): a tab takes in no file this call writes.
    OwnerInTab,
    /// A file that holds a record of it is not written (`detail` names it and its first cause): it would hold a record of bytes that are
    /// not on disk.
    OwnerNotWritten,
    /// Two of its placements ask for different values, and `choices` names no side (`sides`).
    Conflict,
    /// It is outside `component` or `files`.
    NotChosen,
    /// It does not rebuild at the new values.
    DoesNotRebuild,
    /// A passed parameter would not hold the passed value in the saved file.
    NotAsPassed,
    /// During a write: a file it holds a record of was not saved (`detail` names it and what happened), so it is not saved either.
    ChildNotWritten,
}
