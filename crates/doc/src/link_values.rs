//! What a link remembers of its design's own values, and how they compare with the values it passes (#23394): the one comparison and the one
//! decision behind the Browser's "values differ" mark and `component.links`. Nothing here reads a file.
use crate::expr::{self, Kind};
use crate::{DesignLink, Document};
use std::collections::BTreeMap;

impl Document {
    /// The design's own number user parameters, each as text in its own unit (`5 mm`, `30 deg`, `3`): what
    /// [`DesignLink::parameter_source_values`] records. A text parameter, or one whose value does not work out, is passed over.
    pub fn own_parameter_values(&self) -> BTreeMap<String, String> {
        // A unit this build doesn't know can't be compared, nor a value worked out from it: left out.
        let defs: Vec<_> = self.param_defs().into_iter().filter(|d| expr::unit_info(&d.unit).is_some()).collect();
        let (values, _) = expr::eval_params(&defs, crate::params::doc_len(&self.units));
        let own = |p: &&crate::Param| !p.model && !crate::text_params::is_text_unit(&p.unit) && self.text_param(&p.name).is_none();
        self.params
            .iter()
            .filter(own)
            .filter_map(|p| {
                let v = values.get(&p.name)?.to_kind(p.kind()).ok().filter(|v| v.is_finite())?;
                // Twelve significant digits, as a value is reported: `30 deg`, not 29.999….
                let text = match expr::unit_info(&p.unit)? {
                    (Kind::Unitless, _) => format!("{}", expr::round_reported(v)),
                    (_, scale) if scale > 0.0 => format!("{} {}", expr::round_reported(v / scale), p.unit.trim()),
                    _ => return None,
                };
                // A text that doesn't read back as the value (its unit can't hold it) is left out.
                Some((p.name.clone(), text)).filter(|(_, text)| literal(text).is_some_and(|(read, _)| (read - v).abs() <= 1e-9 * v.abs()))
            })
            .collect()
    }
}

/// The component metadata key a generator's insertion leaves on the component it makes (`generator.insert`).
const GENERATOR: &str = "org.solidcraft.generator";

impl Document {
    /// Whether the link of component `comp` passes values to the design file it names: it gives values, whoever set them, and
    /// it is not a generator's link, whose numbers are an ordering code's and are not asked of its file. The one answer to "passes
    /// values": the "values differ" mark, `component.links` and Write Values all ask it.
    pub fn link_passes_values(&self, comp: u64) -> bool {
        self.links.get(&comp).is_some_and(DesignLink::passes_values)
            && !self.components.iter().any(|c| c.id == comp && c.metadata.get(GENERATOR).is_some())
    }
}

impl DesignLink {
    /// Record a read of the link's file: its digest and, in the same step, what the design read from those bytes holds of its own (`file`;
    /// `None` for a STEP file, an importer's file or a design from memory). The only writer of either from a read (#23394).
    pub fn record_read(&mut self, digest: String, file: Option<&Document>) {
        self.parameter_source_values =
            file.map(|doc| doc.own_parameter_values().into_iter().map(|(name, value)| (name, serde_json::Value::String(value))).collect());
        self.parameter_source_sha256 = file.map(|_| digest.clone());
        self.file_sha256 = Some(digest);
    }

    /// It gives values to a design file it names: one half of [`Document::link_passes_values`].
    fn passes_values(&self) -> bool {
        !self.parameters.is_empty() && self.is_design() && !self.path.is_empty()
    }
}

/// How one passed value compares with the file's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueState {
    Equal,
    Differs,
    /// Not known: either side is not a number with a unit, or the two can't be compared.
    Unknown,
}

/// A value's text as a number in base units (mm, radians) and its kind: `<number>` or `<number> <unit>`, the unit as [`expr::unit_info`]
/// reads it (`deg`, `degrees`, `°` alike).
fn literal(text: &str) -> Option<(f64, Kind)> {
    let text = text.trim();
    let (number, unit) = text.split_once(char::is_whitespace).map_or((text, ""), |(n, u)| (n, u.trim()));
    let v = number.parse::<f64>().ok().filter(|v| v.is_finite())?;
    let (kind, scale) = expr::unit_info(unit)?;
    // A value that the conversion loses (too large or too small for the scale) is not known.
    Some((v * scale, kind)).filter(|(b, _)| b.is_finite() && (b / scale - v).abs() <= 1e-9 * v.abs())
}

/// The one comparison of a file's value with a passed one, as numbers in the parameter's unit: `5 mm` and `0.5 cm` are equal. A length and
/// an angle, or text that is not a number with a unit, are not known.
pub fn compare_value(in_file: &str, passed: &str) -> ValueState {
    match (literal(in_file), literal(passed)) {
        (Some((a, ka)), Some((b, kb))) if ka == kb => {
            // A round trip through another unit moves the last digits only.
            if (a - b).abs() <= 1e-9 * a.abs().max(b.abs()) { ValueState::Equal } else { ValueState::Differs }
        }
        _ => ValueState::Unknown,
    }
}

/// What is known of a link's file, as observed elsewhere (it is never read here). `Unchecked` (not looked at yet, not allowed, or not a
/// file) is no evidence the bodies are current.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSeen {
    Unchecked,
    Current,
    Changed,
    Missing,
}

/// The facts the decision needs, gathered whole before it is made.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkFacts {
    pub file: FileSeen,
    /// Whether the link's expressions give other values now than the ones it passed (`values_changed`); why not, when one of them
    /// no longer works out.
    pub passes_other_values: Result<bool, String>,
    /// A parameter it sets by name that this design newly has (from the units the link recorded).
    pub new_match: bool,
}

impl LinkFacts {
    /// Every reason the link's bodies are not the ones its values make, in the one order they are shown in.
    pub fn bodies_reasons(&self) -> impl Iterator<Item = BodiesReason> {
        let reasons = [
            (self.file == FileSeen::Missing).then_some(BodiesReason::FileMissing),
            (self.file == FileSeen::Unchecked).then_some(BodiesReason::NotChecked),
            (self.file == FileSeen::Changed).then_some(BodiesReason::FileChanged),
            self.passes_other_values.as_ref().err().map(|why| BodiesReason::Expression(why.clone())),
            (self.passes_other_values == Ok(true)).then_some(BodiesReason::OtherValues),
            self.new_match.then_some(BodiesReason::NewMatch),
        ];
        reasons.into_iter().flatten()
    }
}

/// Why a link's bodies are not the ones its values make: the link's "keeps its bodies" reasons.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodiesReason {
    FileMissing,
    NotChecked,
    FileChanged,
    Expression(String),
    OtherValues,
    NewMatch,
}

/// What the Browser shows for a link: the mark only for `Differs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It passes no values, links a STEP file or an importer's file, or has no file.
    NotAffected,
    BodiesOutOfDate(BodiesReason),
    Differs,
    /// A value is not known: no record, or no entry for it.
    Unknown,
    Same,
}

/// One value the file holds otherwise than the link passes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub name: String,
    pub in_file: String,
    pub passed: String,
}

/// The decision for one link: whether it keeps a record, the values known to differ and those not known, by name, and what is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkValues {
    pub known: bool,
    pub differs: Vec<Difference>,
    pub unknown: Vec<String>,
    pub outcome: Outcome,
}

impl Default for LinkFacts {
    fn default() -> Self {
        Self { file: FileSeen::Unchecked, passes_other_values: Ok(false), new_match: false }
    }
}

/// The one decision (#23394): which of a link's values differ from its file's, which are unknown, and what is shown. Every reason is looked at;
/// the outcome is the first in this one order: not affected; the bodies' reasons (file missing, not checked, changed, an expression that
/// does not work out, other values passed now, a new by-name match); a known difference; an unknown value.
/// `passes`: whether the link passes values ([`Document::link_passes_values`]).
pub fn decide(link: &DesignLink, passes: bool, facts: &LinkFacts) -> LinkValues {
    let recorded = link.parameter_source_values.as_ref().filter(|_| link.file_sha256.is_some() && link.parameter_source_sha256 == link.file_sha256);
    let (mut differs, mut unknown) = (Vec::new(), Vec::new());
    for (name, passed) in link.parameters.iter().filter(|_| passes) {
        let in_file = recorded.and_then(|values| values.get(name)).and_then(serde_json::Value::as_str);
        match in_file.map_or(ValueState::Unknown, |in_file| compare_value(in_file, passed)) {
            ValueState::Equal => {}
            ValueState::Differs => {
                differs.push(Difference { name: name.clone(), in_file: in_file.unwrap_or_default().into(), passed: passed.clone() })
            }
            ValueState::Unknown => unknown.push(name.clone()),
        }
    }
    let outcome = if !passes {
        Outcome::NotAffected
    } else if let Some(reason) = facts.bodies_reasons().next() {
        Outcome::BodiesOutOfDate(reason)
    } else if !differs.is_empty() {
        Outcome::Differs
    } else if !unknown.is_empty() {
        Outcome::Unknown
    } else {
        Outcome::Same
    };
    LinkValues { known: recorded.is_some(), differs, unknown, outcome }
}

#[cfg(test)]
#[path = "link_values_tests.rs"]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests;
