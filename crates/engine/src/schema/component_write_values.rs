//! Contract and result types for `component.write_link_values` in `cmd/component_write_values.rs`: the values the open design passes,
//! written into the design files it links directly.
use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use super::component_link::{ComponentRef, component_key};

fn component<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ComponentRef>, D::Error> {
    component_key(d, "component")
}

/// Preview (`dry_run: true`), or write (`preview`), the values this design passes into the design files it links directly. Each file is
/// saved as `file.save` saves it, keeping the version it replaces as `<file>.bak`. Undo in this design does not take a file back.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(deny_unknown_fields, extend("anyOf" = [{"required": ["dry_run"]}, {"required": ["preview"]}]))]
pub struct WriteLinkValuesParams {
    /// Only the file this linked component links, by id or name. Every placement of that file in this design still counts. Left out:
    /// every file.
    #[serde(default, deserialize_with = "component")]
    #[schemars(with = "Option<ComponentRef>")]
    pub component: Option<ComponentRef>,
    /// Only these files, as they are linked or as whole paths. Left out: every file.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// Only work out what would be written: the rows, and the `preview` token that writes them.
    #[serde(default)]
    pub dry_run: Option<bool>,
    /// The token a dry run with the same `component` and `files` returned. The write prepares again and writes nothing when the token is
    /// not the one it gets now (its reply is then the new preview).
    #[serde(default)]
    pub preview: Option<String>,
}

/// What `component.write_link_values` returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WriteLinkValuesResult {
    /// The token of these rows, which a write sends back; none when it was stopped before they were worked out.
    pub preview: Option<String>,
    /// Whether a write was carried out (each file then ends as its row says).
    pub committed: bool,
    /// One row per file, in path order.
    pub files: Vec<WriteFileRow>,
    /// Why nothing was written, when a write was asked for and `committed` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// In the warn parameter-check mode: what the call's parameters got wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub param_warnings: Vec<String>,
}

/// One design file this design links directly, with every placement of it.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct WriteFileRow {
    /// The file.
    pub path: String,
    /// Each linked component of this design that links it, and the values it passes.
    pub placements: Vec<WritePlacement>,
    pub state: WriteState,
    /// Each value written, as the file holds it and as it is passed (`ready` and `saved`).
    pub changes: Vec<WriteChange>,
    /// Why it is left out (`left_out`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<WriteReason>,
    /// The reason said, or the message of a failed save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The version a save replaced (`saved`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
}

/// A linked component that links a file, and what it passes.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct WritePlacement {
    pub component: u64,
    pub name: String,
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
    /// Its save failed (`detail`).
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
    /// A link to it kept its bodies: what it passes now is not what its bodies have.
    KeptBodies,
    /// It changed since the link read it, or the link has no record of what it read: Update Links first.
    NotAsRead,
    /// It is reached through a symbolic link, or linked by a name that is not its own resolved path.
    NamedOtherwise,
    /// A newer SolidCraft saved it with something this version keeps but cannot read.
    Newer,
    /// It is signed: not written yet.
    Signed,
    /// It or its backup is open in a tab, or its backup is a file that this design, the file itself or another file this design passes
    /// values to links.
    OpenInTab,
    /// A link to it selects a configuration.
    Configuration,
    /// Two of its placements ask for different values.
    Conflict,
    /// It is outside `component` or `files`.
    NotChosen,
    /// It does not rebuild at the new values.
    DoesNotRebuild,
    /// A passed parameter would not hold the passed value in the saved file.
    NotAsPassed,
}
