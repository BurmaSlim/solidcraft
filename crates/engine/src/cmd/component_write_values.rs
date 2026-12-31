//! Write Values to Design (`component.write_link_values`): the values this design passes to the design files it links, and those they
//! pass to the files they link, at every level, written into those files, so that each opens on its own at the values it is given.
//!
//! [`prepare_plan`] changes nothing. It reads every design file this design reaches through design links, each once, with no early return
//! ([`read_all`]); then, every file that links another before it, it works out what each placement asks from the design that holds it as
//! that design will be written, and prepares in memory at the new values the files that no fact stops ([`prepare_each`]). [`decide`] works
//! out the write set and each file's row from those facts alone; it reads nothing. The bytes of the files in the set are made last, each
//! file before the files that link it, each of those holding it as it is saved ([`make_bytes`]); a file whose bytes can't be made is a
//! fact, and the set is worked out again. [`publish`] decides nothing and reads no linked file: it compares what prepare saw with what is
//! there now, saves each `ready` file's prepared bytes as `file.save` saves them, each before the files that link it, and records the
//! reads; a file whose save fails or that Cancel comes before stops the files that hold a record of it ([`stop_recorders`]). A preview is prepare alone; a
//! write prepares again, and writes nothing unless the token of what it found is the token of the preview it was given. A caller that kept
//! a preview's plan ([`Session::preview_link_values`]) may offer it to that write ([`Session::offer_link_values`]), which then doesn't
//! prepare again while everything the plan was worked out from is as it was.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use solidcraft_doc::config::{RuleEffect, RuleTrace};
use solidcraft_doc::link_values::{BodiesReason, FileSeen, ValueState, compare_value};
use solidcraft_doc::{DesignLink, Document, FeatureKind};
use solidcraft_io::design_lock::{self, FileStamp};

use super::super::design_link::{absolute, compared, link_paths, real_file, resolve};
use super::super::file;
use super::parameters::{MAX_DEPTH, collect_kept, hold_as_written, link_facts_in, settable, with_own_report, without_drive};
use crate::params::bad;
use crate::schema::component_write_values::{WriteChange, WriteFileRow, WriteLinkValuesResult, WritePlacement, WriteReason, WriteSide, WriteState};
use crate::{EngineError, Result, Session};

const CMD: &str = "component.write_link_values";

#[path = "component_link_all_designs.rs"]
pub(super) mod all_designs;

/// What is known of one placement of a file: a linked component, of this design or of a file read here, that links it.
#[derive(Clone, Debug, Default)]
pub(super) struct PlacementFacts {
    pub component: u64,
    pub name: String,
    /// The file of the design that holds it; `None`: this design.
    pub owner: Option<String>,
    /// The name it links the file by, whole.
    pub linked: String,
    /// Why it can't read the file whatever the file holds: its name is refused, or its linked bodies are gone.
    pub refused: Option<String>,
    /// Why it keeps its bodies: what it passes now is not what they were made with.
    pub kept: Option<String>,
    /// Whether its record of the file is the bytes read now; `None`: it has no record.
    pub as_read: Option<bool>,
    /// Its name is not the file's own resolved path (a symbolic link on the way).
    pub named_otherwise: bool,
    pub configuration: bool,
    /// What it asks the file for: the values it passes (`DesignLink::parameters`), none when it passes none
    /// ([`Document::link_passes_values`]), in the design that holds it as that design is written.
    pub asked: BTreeMap<String, String>,
    /// Its link keeps a fingerprint of the file, which replacing the file changes: the design that holds it is written with the file.
    pub records: bool,
    /// The values its build of the file applies (`DesignLink::parameters`), a generator's too, which it does not ask.
    pub builds_with: BTreeMap<String, String>,
}

/// What is known of one design file read here. `path` is its real one, for comparing; a refused name is given as it is.
#[derive(Clone, Debug, Default)]
pub(super) struct FileFacts {
    pub path: String,
    pub placements: Vec<PlacementFacts>,
    /// Why its bytes can't be read, or can't be read as a design.
    pub unreadable: Option<String>,
    /// The digest of its bytes; `None`: they can't be read.
    pub digest: Option<String>,
    /// The path it was read through and its size and time just before, also of one that can't be read; `None`: a name that is refused.
    pub seen: Option<(String, Option<FileStamp>)>,
    /// A newer SolidCraft saved it with something this version keeps but can't read.
    pub newer: bool,
    /// It carries signature records, valid or not.
    pub signed: bool,
    /// It or its backup is open in a tab that the call gave no snapshot of, or is this design's own file.
    pub in_tab: bool,
    /// It is a design open in a tab that the call gave: read from that tab, and written there, never on disk.
    pub tab: bool,
    /// Why it is not written because of a tab: the tab it is open in can't be written there, or the backup of a tab's file is it or
    /// its backup.
    pub tab_refused: Option<String>,
    /// A design open in a tab given whose live links record it (its file), whether or not that tab can be written: a tab takes in no file
    /// written here.
    pub tab_records: Option<String>,
    /// The real path of its backup, which its save replaces; `None`: a name that is refused.
    pub backup: Option<String>,
    /// The files its own links and its drawings' sources lead to, each as it names them.
    pub names: BTreeSet<String>,
    /// Who names its backup among the designs read here ([`name_backups`]), in the words said: "this design links".
    pub backup_named: Option<String>,
    pub chosen: bool,
    /// Its own values, as a link records them (`Document::own_parameter_values`).
    pub own: BTreeMap<String, String>,
    /// Its number parameters a value is written to: each a plain value that no rule drives. Any other is only checked.
    pub writable: BTreeSet<String>,
    /// Its text parameters: never written, never a reason.
    pub text: BTreeSet<String>,
    /// What preparing it at the new values gave; `None`: not prepared.
    pub prepared: Option<Prepared>,
    /// Why it is left out whatever it holds: it is in a loop of links, or deeper than linked designs drive each other.
    pub chain: Option<String>,
    /// Why it is not written, found once the write set was worked out: its bytes can't be made, or a file that records it can't hold it
    /// as it is saved.
    pub late: Option<Reason>,
    /// The placement whose side the call chose for it: the file of the design that holds it (`None`: this design) and its component.
    pub choice: Option<(Option<String>, u64)>,
    /// A listing's read: no file is there.
    pub missing: bool,
    /// A listing's read: not read, past what one listing reads ([`MAX_LISTED_FILES`], [`MAX_LISTED_BYTES`]).
    pub cut: bool,
    /// A listing's read: the bytes its design expands to without its saved model, as a copy of it is charged.
    pub expanded: u64,
    /// A listing's read: how many of its links' names are refused, which keep the first one's text.
    pub refusals: usize,
}

/// A file prepared in memory at the new values.
#[derive(Clone, Debug, Default)]
pub(super) struct Prepared {
    /// Why it does not rebuild at them.
    pub fails: Option<String>,
    /// Its own values once they are set, as [`FileFacts::own`] says them.
    pub evaluated: BTreeMap<String, String>,
}

/// One reason a file is left out, and what is said.
type Reason = (WriteReason, String);

/// The parameters written in `f`, each with what `asks` ask of it: those it holds as a plain value that does not agree with every ask. A
/// formula's value is only checked.
fn written<'a>(f: &FileFacts, asks: impl Iterator<Item = (&'a String, &'a String)>) -> BTreeMap<&'a String, Vec<&'a String>> {
    let mut asked: BTreeMap<&String, Vec<&String>> = BTreeMap::new();
    for (name, value) in asks.filter(|(name, _)| f.writable.contains(*name)) {
        asked.entry(name).or_default().push(value);
    }
    asked.retain(|name, asked| !f.own.get(*name).is_some_and(|old| asked.iter().all(|new| compare_value(old, new) == ValueState::Equal)));
    asked
}

/// Whether two values asked are the same ask: the same words, or equal as numbers in their unit.
fn same(a: &str, b: &str) -> bool {
    a == b || compare_value(a, b) == ValueState::Equal
}

/// Whether a placement could be written whatever the others ask: it has no reason of its own.
fn counts(p: &PlacementFacts) -> bool {
    p.refused.is_none() && p.kept.is_none() && p.as_read == Some(true) && !p.named_otherwise && !p.configuration
}

/// The placements of a file that ask it for different values.
#[derive(Clone, Debug, Default)]
pub(super) struct Sides {
    /// The parameters written that two sides ask different values of.
    pub conflict: Vec<String>,
    /// Each side: what it asks of each of `conflict` (in the words of the first placement that asks that value) and its placements, by
    /// their place in the file's.
    pub sides: Vec<(BTreeMap<String, String>, Vec<usize>)>,
    /// The side of the placement the call chose ([`FileFacts::choice`]); `None` when it names none on a side.
    pub chosen: Option<usize>,
}

/// The one place the sides of `f` are worked out, for the preview, the write and the reply, from what its placements ask as they are.
/// Only a placement with no reason of its own counts. A parameter written is in question when two of those ask values of it that
/// differ, and they fall in two groups, each value with the first it equals: two asks that can't be compared are no conflict. A side is
/// the placements that ask the same of each parameter in question; one that asks none of them is on none.
fn sides(f: &FileFacts) -> Sides {
    let counted: Vec<usize> = (0..f.placements.len()).filter(|&i| counts(&f.placements[i])).collect();
    let groups = |values: &[&String]| {
        let mut firsts: Vec<String> = Vec::new();
        for value in values {
            if !firsts.iter().any(|first| same(first, value)) {
                firsts.push((*value).clone());
            }
        }
        firsts
    };
    let differ = |vs: &[&String]| vs.iter().enumerate().any(|(i, a)| vs[i + 1..].iter().any(|b| compare_value(a, b) == ValueState::Differs));
    let asked = written(f, counted.iter().flat_map(|&i| &f.placements[i].asked));
    let (conflict, firsts): (Vec<String>, Vec<Vec<String>>) =
        asked.into_iter().filter(|(_, vs)| differ(vs) && groups(vs).len() > 1).map(|(name, vs)| (name.clone(), groups(&vs))).unzip();
    let mut sides: Vec<(Vec<Option<usize>>, BTreeMap<String, String>, Vec<usize>)> = Vec::new();
    for &i in &counted {
        let asks = &f.placements[i].asked;
        let key: Vec<Option<usize>> =
            conflict.iter().zip(&firsts).map(|(name, firsts)| asks.get(name).and_then(|v| firsts.iter().position(|first| same(first, v)))).collect();
        if key.iter().all(Option::is_none) {
            continue;
        }
        match sides.iter_mut().find(|side| side.0 == key) {
            Some(side) => side.2.push(i),
            None => {
                let values =
                    conflict.iter().zip(&firsts).zip(&key).filter_map(|((name, firsts), k)| Some((name.clone(), firsts.get((*k)?)?.clone())));
                let values = values.collect();
                sides.push((key, values, vec![i]));
            }
        }
    }
    let chosen = f.choice.as_ref().and_then(|(owner, component)| {
        let at = f.placements.iter().position(|p| p.owner == *owner && p.component == *component)?;
        sides.iter().position(|side| side.2.contains(&at))
    });
    Sides { conflict, sides: sides.into_iter().map(|(_, values, placements)| (values, placements)).collect(), chosen }
}

/// With a side chosen, each placement of `f` that asks a parameter in question for something the file will not hold: other than the
/// chosen side's value, or than the file's own where that side asks nothing of it. It asks other values by design.
fn aside(f: &FileFacts, s: &Sides) -> Vec<bool> {
    let Some((chosen, _)) = s.chosen.and_then(|k| s.sides.get(k)) else { return vec![false; f.placements.len()] };
    let held = |name: &String| chosen.get(name).or_else(|| f.own.get(name));
    let off = |p: &PlacementFacts| s.conflict.iter().any(|name| p.asked.get(name).is_some_and(|v| held(name).is_none_or(|h| !same(h, v))));
    f.placements.iter().map(off).collect()
}

/// What each placement of `f` asks, as the write takes it: one aside of the chosen side asks nothing of the parameters in question, and
/// what it asks of the others stands.
fn asks(f: &FileFacts) -> Vec<Vec<(&String, &String)>> {
    let s = sides(f);
    let aside = aside(f, &s);
    f.placements.iter().zip(aside).map(|(p, aside)| p.asked.iter().filter(|(name, _)| !(aside && s.conflict.contains(name))).collect()).collect()
}

/// The values written to `f`.
fn changes(f: &FileFacts) -> Vec<WriteChange> {
    let change = |(name, asked): (&String, Vec<&String>)| {
        let new = asked.first()?.to_string();
        Some(WriteChange { old: f.own.get(name).cloned(), name: name.clone(), new })
    };
    written(f, asks(f).into_iter().flatten()).into_iter().filter_map(change).collect()
}

/// Why the call's choice for `f` is refused: `f`'s placements agree, or the placement it names is on no side.
fn choice_refused(f: &FileFacts) -> Option<String> {
    let (owner, component) = f.choice.as_ref()?;
    let (s, file) = (sides(f), file_name(&f.path));
    if s.conflict.is_empty() {
        return Some(format!("`{file}`: its placements don't ask it for different values"));
    }
    let held = owner.as_deref().map(|o| format!(" in `{}`", file_name(o))).unwrap_or_default();
    s.chosen
        .is_none()
        .then(|| format!("`{file}`: component {component}{held} is on no side: it has a reason of its own, or asks nothing in question"))
}

/// The reasons the facts gathered before anything is prepared give (the first eleven).
fn reasons_before_preparing(f: &FileFacts) -> Vec<Reason> {
    let mut r = Vec::new();
    let first = |what: &dyn Fn(&PlacementFacts) -> Option<String>| f.placements.iter().find_map(what);
    if let Some(why) = f.unreadable.clone().or_else(|| first(&|p| p.refused.clone())) {
        r.push((WriteReason::Unreadable, why));
    }
    if let Some(why) = first(&|p| p.kept.as_ref().map(|why| format!("{} keeps its bodies: {why}", who(p)))).or_else(|| f.chain.clone()) {
        r.push((WriteReason::KeptBodies, why));
    }
    let not_as_read = |p: &PlacementFacts| match p.as_read {
        Some(true) => None,
        Some(false) => Some(format!("it changed since {} read it: run Update Links before writing values", who(p))),
        None => Some(format!("{} has no record of what it read from it: run Update Links before writing values", who(p))),
    };
    if let Some(why) = first(&not_as_read) {
        r.push((WriteReason::NotAsRead, why));
    }
    if let Some(why) = first(&|p| p.named_otherwise.then(|| format!("{} links it as {}, through a symbolic link", who(p), p.linked))) {
        r.push((WriteReason::NamedOtherwise, why));
    }
    if f.newer {
        r.push((WriteReason::Newer, "saved by a newer SolidCraft, with something this version keeps but can't read".into()));
    }
    if f.signed {
        r.push((WriteReason::Signed, "signed design: not written yet".into()));
    }
    if let Some(why) = &f.tab_refused {
        r.push((WriteReason::OpenInTab, why.clone()));
    } else if f.in_tab {
        r.push((WriteReason::OpenInTab, "open in a tab: write from there, or close it".into()));
    } else if let Some(who) = &f.backup_named {
        let backup = solidcraft_io::backup_path(Path::new(&f.path));
        let name = backup.file_name().unwrap_or_default().to_string_lossy();
        r.push((WriteReason::OpenInTab, format!("its backup `{name}` is a file {who}")));
    }
    if let Some(why) = first(&|p| p.configuration.then(|| format!("{} selects a configuration", who(p)))) {
        r.push((WriteReason::Configuration, why));
    }
    let s = sides(f);
    if !s.conflict.is_empty() && s.chosen.is_none() {
        let said = |name: &String| {
            let each = f.placements.iter().filter_map(|p| Some(format!("{} {}", who(p), p.asked.get(name)?)));
            format!("`{name}`: {}", each.collect::<Vec<_>>().join(", "))
        };
        r.push((
            WriteReason::Conflict,
            format!("its placements ask for different values: {}", s.conflict.iter().map(said).collect::<Vec<_>>().join("; ")),
        ));
    }
    if !f.chosen {
        r.push((WriteReason::NotChosen, "outside the selection".into()));
    }
    r
}

/// Whether `f` is prepared: nothing stops it and it has values to write.
pub(super) fn needs_preparing(f: &FileFacts) -> bool {
    reasons_before_preparing(f).is_empty() && !changes(f).is_empty()
}

/// A placement as a reason says it: its component, and the file that holds it when that is not this design.
fn who(p: &PlacementFacts) -> String {
    match &p.owner {
        None => p.name.clone(),
        Some(owner) => format!("{} in `{}`", p.name, file_name(owner)),
    }
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(|| path.to_owned(), |name| name.to_string_lossy().into_owned())
}

/// Every reason of its own `f` is left out for: each one stops it.
fn reasons(f: &FileFacts) -> Vec<Reason> {
    let mut r = reasons_before_preparing(f);
    r.extend(f.late.clone());
    let writes = !changes(f).is_empty();
    // A file with nothing to write holds its own values; one with values to write holds what preparing it gave.
    let held = match (&f.prepared, writes) {
        (Some(prepared), true) => {
            if let Some(why) = &prepared.fails {
                r.push((WriteReason::DoesNotRebuild, why.clone()));
            }
            Some(&prepared.evaluated)
        }
        (None, true) => {
            r.push((WriteReason::DoesNotRebuild, "it was not prepared at the new values".into()));
            None
        }
        (_, false) => Some(&f.own),
    };
    if let Some(held) = held {
        let off: Vec<String> = asks(f)
            .into_iter()
            .flatten()
            .filter(|(name, _)| !f.text.contains(*name))
            .filter(|(name, asked)| held.get(*name).is_none_or(|v| compare_value(v, asked) != ValueState::Equal))
            .map(|(name, asked)| {
                format!("`{name}` would be {}, not {asked}", held.get(name).map_or("no value it can be shown to hold", String::as_str))
            })
            .collect();
        if !off.is_empty() {
            r.push((WriteReason::NotAsPassed, format!("a formula or a rule in the file decides otherwise: {}", off.join("; "))));
        }
    }
    r
}

/// The files read, as the records they hold of each other: for each file, the files that record it and the files it records (by index),
/// and an order that puts every file that links another before it, ties by path, the files in a loop of links last.
struct Graph {
    recorders: Vec<Vec<usize>>,
    records: Vec<Vec<usize>>,
    order: Vec<usize>,
}

impl Graph {
    fn of(facts: &[FileFacts]) -> Graph {
        let index: BTreeMap<&str, usize> = facts.iter().enumerate().map(|(i, f)| (f.path.as_str(), i)).collect();
        let n = facts.len();
        let (mut recorders, mut records) = (vec![Vec::new(); n], vec![Vec::new(); n]);
        let (mut links, mut owners) = (vec![BTreeSet::new(); n], vec![0usize; n]);
        for (child, f) in facts.iter().enumerate() {
            for p in &f.placements {
                let Some(&owner) = p.owner.as_deref().and_then(|o| index.get(o)) else { continue };
                if owner != child && links[owner].insert(child) {
                    owners[child] += 1;
                }
                // A tab's file is not replaced: no file records it.
                if p.records && !f.tab && !recorders[child].contains(&owner) {
                    recorders[child].push(owner);
                    records[owner].push(child);
                }
            }
        }
        let mut ready: BTreeSet<(&str, usize)> = (0..n).filter(|i| owners[*i] == 0).map(|i| (facts[i].path.as_str(), i)).collect();
        let mut order = Vec::with_capacity(n);
        while let Some((_, i)) = ready.pop_first() {
            order.push(i);
            for &child in &links[i] {
                owners[child] -= 1;
                if owners[child] == 0 {
                    ready.insert((facts[child].path.as_str(), child));
                }
            }
        }
        let placed: BTreeSet<usize> = order.iter().copied().collect();
        let mut rest: Vec<usize> = (0..n).filter(|i| !placed.contains(i)).collect();
        rest.sort_by(|a, b| facts[*a].path.cmp(&facts[*b].path));
        order.extend(rest);
        Graph { recorders, records, order }
    }

    /// The largest set of files in which each file has no reason of its own (`stopped`), has something to write (a value: `writes`, or
    /// a file it records in the set), and has every file that records it in the set; this design counts as in it. Each condition only
    /// fails as files leave the set, so taking out, until none is taken out, every file that fails one gives the largest.
    fn largest(&self, stopped: &[bool], writes: &[bool]) -> Vec<bool> {
        let mut set: Vec<bool> = stopped.iter().map(|stopped| !stopped).collect();
        let fails = |set: &[bool], i: usize| !(writes[i] || self.records[i].iter().any(|&c| set[c])) || self.recorders[i].iter().any(|&r| !set[r]);
        while let Some(i) = (0..set.len()).find(|&i| set[i] && fails(&set, i)) {
            set[i] = false;
        }
        set
    }

    /// Every file that records `i`, through every level.
    fn above(&self, i: usize) -> BTreeSet<usize> {
        let (mut above, mut todo) = (BTreeSet::new(), vec![i]);
        while let Some(at) = todo.pop() {
            todo.extend(self.recorders[at].iter().copied().filter(|&r| above.insert(r)));
        }
        above
    }
}

/// Each file's row, from its facts alone, every file that links another before it. A file is written when it is in the write set
/// ([`Graph::largest`]). One that is not, and has no reason of its own before `owner_not_written` in the order, is `owner_not_written`
/// when a file that records it is stopped and it would be written were every file above it free and its own later reasons set aside;
/// the reason names that file and the first cause above it.
pub(super) fn decide(facts: &[FileFacts]) -> Vec<WriteFileRow> {
    let graph = Graph::of(facts);
    let n = facts.len();
    let mut own: Vec<Vec<Reason>> = facts.iter().map(reasons).collect();
    // A tab takes in no file written here: a file on disk a tab records is left out, naming the tab.
    for i in (0..n).filter(|&i| !facts[i].tab) {
        let tab = graph.recorders[i].iter().filter(|&&r| facts[r].tab).map(|&r| &facts[r].path).min();
        if let Some(tab) = tab.or(facts[i].tab_records.as_ref()) {
            let said = format!("`{}`, which links it, is open in a tab: write values from that tab", file_name(tab));
            own[i].push((WriteReason::OwnerInTab, said));
        }
    }
    let early = |i: usize| own[i].iter().any(|(r, _)| *r < WriteReason::OwnerNotWritten);
    let stopped: Vec<bool> = own.iter().map(|r| !r.is_empty()).collect();
    let writes: Vec<bool> = facts.iter().map(|f| !changes(f).is_empty()).collect();
    let set = graph.largest(&stopped, &writes);
    // Owners first: which file stops each one, and the first cause it is said with. A file in a loop of links has a reason of its own,
    // so it stops the files it records from the start; the files below one come after it again on the second time round.
    let said = |i: usize, why: &str| format!("`{}`: {why}", file_name(&facts[i].path));
    let mut by_owner: Vec<Option<Reason>> = vec![None; n];
    let mut cause: Vec<Option<String>> = (0..n).map(|i| own[i].iter().min().map(|(_, why)| said(i, why))).collect();
    for &i in graph.order.iter().chain(&graph.order) {
        by_owner[i] = None;
        let blocked = |r: &usize| cause[*r].is_some();
        let first = graph.recorders[i].iter().filter(|r| blocked(r)).min_by(|a, b| facts[**a].path.cmp(&facts[**b].path)).copied();
        if let Some(owner) = first.filter(|_| !set[i] && !early(i)) {
            let mut freed = stopped.clone();
            for a in graph.above(i).into_iter().chain([i]) {
                freed[a] = false;
            }
            if graph.largest(&freed, &writes)[i] {
                let said =
                    format!("`{}`, which links it, is not written: {}", file_name(&facts[owner].path), cause[owner].clone().unwrap_or_default());
                by_owner[i] = Some((WriteReason::OwnerNotWritten, said));
            }
        }
        cause[i] = match own[i].iter().chain(&by_owner[i]).min() {
            Some((WriteReason::OwnerNotWritten, _)) => first.and_then(|owner| cause[owner].clone()),
            Some((_, why)) => Some(said(i, why)),
            None => None,
        };
    }
    // A file a link passes values to has a row, and so has every file that records a file with a row.
    let mut row: Vec<bool> = facts.iter().map(|f| f.placements.iter().any(|p| !p.asked.is_empty())).collect();
    while let Some(i) = (0..n).find(|&i| !row[i] && graph.records[i].iter().any(|&c| row[c])) {
        row[i] = true;
    }
    let rows = graph.order.iter().copied().filter(|&i| row[i]);
    rows.map(|i| {
        let f = &facts[i];
        let placements = f
            .placements
            .iter()
            .map(|p| WritePlacement { component: p.component, name: p.name.clone(), held_in: p.owner.clone(), values: p.asked.clone() })
            .collect();
        let mut row = WriteFileRow {
            path: f.path.clone(),
            placements,
            state: WriteState::Unchanged,
            changes: Vec::new(),
            records: Vec::new(),
            reason: None,
            detail: None,
            backup: None,
            tab: f.tab,
            sides: Vec::new(),
            chosen: None,
            still_differ: Vec::new(),
        };
        if set[i] {
            row.state = WriteState::Ready;
            row.changes = changes(f);
            row.records = graph.records[i].iter().filter(|&&c| set[c]).map(|&c| facts[c].path.clone()).collect();
        } else if let Some((reason, why)) = own[i].iter().chain(&by_owner[i]).min() {
            (row.state, row.reason, row.detail) = (WriteState::LeftOut, Some(*reason), Some(why.clone()));
        }
        // The sides of a file that only its conflict stops, or would: the choice can be made, changed and taken back.
        let s = sides(f);
        if !s.conflict.is_empty() && !own[i].iter().chain(&by_owner[i]).any(|(r, _)| *r < WriteReason::Conflict) {
            row.sides = s.sides.iter().map(|(values, placements)| WriteSide { values: values.clone(), placements: placements.clone() }).collect();
            row.chosen = s.chosen;
            let asked =
                |p: &PlacementFacts| p.asked.iter().filter(|(name, _)| s.conflict.contains(name)).map(|(n, v)| (n.clone(), v.clone())).collect();
            let still = |(p, _): (&PlacementFacts, bool)| WritePlacement {
                component: p.component,
                name: p.name.clone(),
                held_in: p.owner.clone(),
                values: asked(p),
            };
            row.still_differ = f.placements.iter().zip(aside(f, &s)).filter(|(_, aside)| *aside).map(still).collect();
        }
        row
    })
    .collect()
}

/// A name, as the file it leads to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Named {
    /// The file's real path (its own text when there is no such file), in the one form paths are compared in.
    File(String),
    /// A name refused before the disk may be asked anything about it (a network location not allowed, a device), as given.
    Refused(String),
}

/// Why the name `name` in the design at `own` is refused before the disk is asked anything: a network location or a device by its text, or
/// a file outside the caller's folders.
fn refused(own: Option<&str>, name: &str) -> Option<String> {
    let whole = absolute(&resolve(own, name)).display().to_string();
    asked_of(Path::new(&whole));
    #[cfg(test)]
    if REFUSE.with(|r| r.borrow().as_ref().is_some_and(|(by, file)| own.is_some_and(|o| o.ends_with(by.as_str())) && name.ends_with(file.as_str()))) {
        return Some("a test's refusal".into());
    }
    let checked = solidcraft_io::vfs::design_path_refusal(name, own).map_or(Ok(()), |_| solidcraft_io::vfs::check_design_path(name, own));
    checked.and_then(|()| solidcraft_io::vfs::check_design_path(&whole, own)).err().map(|e| e.to_string())
}

/// What the link or chosen name `name` of the design at `own` leads to: its `..` goes by its text, as when it is read.
fn named(own: Option<&str>, name: &str) -> Named {
    let whole = resolve(own, name);
    match refused(own, name) {
        None => Named::File(real(&absolute(&whole))),
        Some(_) => Named::Refused(whole.display().to_string()),
    }
}

/// The real path of `opened`, in the one form paths are compared in; of a file that is missing, that of its folder goes before its name.
fn real(opened: &Path) -> String {
    asked_of(opened);
    let missing = || Some(real_file(opened.parent()?)?.join(opened.file_name()?));
    compared(&real_file(opened).or_else(missing).unwrap_or_else(|| absolute(opened)))
}

/// The file a tab opened by `name` leads to now, as it compares with a linked one: the disk works out its `..`, as when it was opened. The
/// window opened it, so its own server may be asked, whoever's command this is. `None`: a device.
fn opened_file(name: &str) -> Option<String> {
    solidcraft_io::vfs::design_path_refusal(name, Some(name)).is_none().then(|| real(Path::new(name)))
}

/// The file the link name `name` (a component link's or a drawing source's) of the design at `own` leads to now, whoever's command this is: the master's links are the master's, as
/// its tabs are the window's. `None`: a device, or a server that is not allowed.
fn linked_file(own: Option<&str>, name: &str) -> Option<String> {
    let whole = absolute(&resolve(own, name));
    let allowed = |name: &str| solidcraft_io::vfs::design_path_refusal(name, own).is_none();
    (allowed(name) && allowed(&whole.display().to_string())).then(|| real(&whole))
}

/// A side chosen for a file: the file and the design that holds the placement (`None`: this design), each as a name leads to it, and the
/// placement's component.
#[derive(Clone, Debug, PartialEq)]
struct Choice {
    file: String,
    held_in: Option<String>,
    component: u64,
}

/// What a call asks for.
struct Request {
    component: Option<u64>,
    files: Option<Vec<Named>>,
    choices: Vec<Choice>,
    /// As given, for the token: an omitted key is not an empty one.
    given: Value,
}

impl Request {
    /// A component chosen for a preview that is gone, or links no file, by the time of the write chooses nothing: the write then answers
    /// with the new preview.
    fn read(s: &Session, p: &Value, write: bool) -> Result<Request> {
        let component = match p.get("component") {
            None | Some(Value::Null) => None,
            Some(_) => match super::component_key(s, p, "component", CMD) {
                Ok(comp) if s.doc.links.contains_key(&comp) => Some(comp),
                _ if write => Some(u64::MAX),
                Ok(_) => return Err(bad(CMD, "that component links no design file")),
                Err(e) => return Err(e),
            },
        };
        let files = match p.get("files") {
            None | Some(Value::Null) => None,
            Some(Value::Array(list)) => {
                let file = |v: &Value| v.as_str().map(|f| named(s.path.as_deref(), f));
                Some(list.iter().take_while(going).map(file).collect::<Option<Vec<_>>>().ok_or_else(|| bad(CMD, "`files` must be a list of paths"))?)
            }
            Some(_) => return Err(bad(CMD, "`files` must be a list of paths")),
        };
        let named = |name: &str| match named(s.path.as_deref(), name) {
            Named::File(path) | Named::Refused(path) => path,
        };
        let choice = |c: &Value| {
            let file = |key: &str| c.get(key).and_then(Value::as_str).map(named);
            let held_in = match c.get("in") {
                None | Some(Value::Null) => None,
                Some(_) => Some(file("in")?),
            };
            Some(Choice { file: file("file")?, held_in, component: c.get("component")?.as_u64()? })
        };
        let shape = || bad(CMD, "`choices` must be a list of {file, in?, component}");
        let choices = match p.get("choices") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(list)) => list.iter().take_while(going).map(choice).collect::<Option<Vec<_>>>().ok_or_else(shape)?,
            Some(_) => return Err(shape()),
        };
        if choices.iter().enumerate().any(|(i, c)| choices[..i].iter().any(|d| d.file == c.file)) {
            return Err(bad(CMD, "`choices` names a file twice: choose one side for each file"));
        }
        let mut given = p.clone();
        if let Some(given) = given.as_object_mut() {
            given.retain(|key, _| key != "dry_run" && key != "preview");
        }
        Ok(Request { component, files, choices, given })
    }

    /// Whether `file` is chosen; `below`: it is the file of the chosen component or below it. A refused name chooses nothing.
    fn chooses(&self, file: &Named, below: bool) -> bool {
        (self.component.is_none() || below) && self.files.as_ref().is_none_or(|files| matches!(file, Named::File(_)) && files.contains(file))
    }
}

/// A design file read here.
struct Node {
    named: Named,
    read: Option<Read>,
    /// Its design as read, without its model.
    doc: Option<Document>,
    /// It prepared at the new values.
    prepared: Option<Session>,
    /// The tab given that it is read from and written in.
    tab: Option<usize>,
    /// The digest of its design prepared in its tab ([`tab_content`]).
    content: Option<String>,
}

/// A design link of this design (`owner` `None`) or of a file read here to a design file (`child` `None`: this design's own file).
struct Edge {
    owner: Option<usize>,
    component: u64,
    child: Option<usize>,
    /// Its name, whole.
    whole: PathBuf,
    /// Why its name is refused: in a listing, the first refusal of its file stands for the others.
    refused: Option<std::sync::Arc<str>>,
    named_otherwise: bool,
}

/// A file's bytes and stamp, with the path they were read through: the one a write saves to.
struct Read {
    file: PathBuf,
    bytes: Vec<u8>,
    disk: Option<FileStamp>,
}

/// A prepared file's save, made before anything is written.
struct Save {
    file: String,
    session: Session,
    container: bool,
    encoded: file::Encoded,
    /// The digest a link keeps of the bytes.
    digest: String,
    /// The digest of the design they hold ([`content`]), which the token binds.
    content: String,
    /// Its bodies as it is saved, for this design's placements of it.
    bodies: Option<super::Linked>,
    /// Those of each placement aside of the chosen side, by the file that holds it (`None`: this design) and its component, built at the
    /// values it asks ([`aside_bodies`]); `None`: one of this design's that takes nothing in.
    aside: BTreeMap<(Option<String>, u64), Option<super::Linked>>,
}

/// What a preview shows and a write carries out, with what it was worked out from.
pub struct Plan {
    files: Vec<(WriteFileRow, Option<Save>)>,
    token: String,
    request: Value,
    /// The request's choices, as their names led then.
    choices: Vec<Choice>,
    doc: Arc<Document>,
    design: craft_plugin::DesignToken,
    path: Option<String>,
    tabs: Vec<String>,
    /// The version of each tab given, by its file as opened.
    given: Vec<(String, TabVersion)>,
    /// Each `ready` tab's design prepared at its new values, by its row's path.
    edits: BTreeMap<String, TabEdit>,
    preferences: Preferences,
    /// [`FileFacts::seen`] of each file.
    stamps: Vec<(String, Option<FileStamp>)>,
    /// The design's drawing files, whose names a save must not replace.
    drawings: BTreeMap<u64, String>,
}

/// The tabs given as a plan keeps them.
fn versions(given: &[TabSnapshot]) -> Vec<(String, TabVersion)> {
    given.iter().map(|tab| (tab.path.clone(), tab.version.clone())).collect()
}

impl Plan {
    /// Whether the design, the tabs and the tabs given (`given`) are the ones it was worked out from.
    fn fits(&self, s: &Session, given: &[TabSnapshot]) -> bool {
        let same = |((path, version), tab): (&(String, TabVersion), &TabSnapshot)| *path == tab.path && version.same(&tab.version);
        Arc::ptr_eq(&self.doc, &s.doc)
            && self.design == s.design_token()
            && self.path == s.path
            && self.tabs == s.open_designs.files()
            && self.drawings == s.drawing_files
            && self.given.len() == given.len()
            && self.given.iter().zip(given).all(same)
    }

    /// Whether everything it was worked out from is as it was: the design, the tabs and those given, the preferences, and each file's size
    /// and time, whether it is written or not. No file is read.
    pub fn is_current(&self, s: &Session, given: &[TabSnapshot]) -> bool {
        self.fits(s, given) && self.preferences == Preferences::of(s) && self.stamps.iter().all(|(name, then)| stamp(name) == *then)
    }

    fn rows(&self) -> Vec<WriteFileRow> {
        self.files.iter().map(|(row, _)| row.clone()).collect()
    }
}

/// What the thread that asks for a preview holds and a prepare reads, for a thread that makes it: the one place where such a member is added.
pub struct Caller {
    /// The folders it may read, and the hosts allowed for this one action.
    access: solidcraft_io::vfs::ThreadContext,
}

impl Caller {
    /// This thread's.
    pub fn current() -> Self {
        Self { access: solidcraft_io::vfs::ThreadContext::current() }
    }

    fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        self.access.run(f)
    }
}

/// A design open in another tab, as its snapshot was taken: an edit made from the snapshot is adopted only by the tab as it was then.
#[derive(Clone)]
pub struct TabVersion {
    uid: u64,
    revision: craft_plugin::DesignToken,
    doc: Arc<Document>,
    read_only: bool,
    pending_moves: BTreeMap<u64, solidcraft_doc::Mat>,
    /// Its drawing files, whose names a save must not replace.
    drawings: BTreeMap<u64, String>,
    /// The window is changing it (a sketch, a feature edit, a dialog or tool, a change computing or waiting, an assistant's turn), or a
    /// mode is open in it (Assemble, Annotate), whose Cancel or Finish would take an edit made now with it.
    busy: bool,
}

impl TabVersion {
    fn of(s: &Session, busy: bool) -> Self {
        let (revision, doc, read_only, pending_moves) = (s.design_token(), s.doc.clone(), s.read_only, s.pending_moves.clone());
        // What the session is in the middle of, which a later Cancel, Finish or landing would take an edit made now with.
        let held = s.mode_entry().is_some() || s.active_sketch.is_some() || s.sketch_entry.is_some() || s.active_sheet_sketch.is_some();
        let held = held || s.has_checkpoints() || s.forms_prototype.is_some() || s.recheck.is_some() || s.provisional;
        let held = held || s.sketch_finish_pending || !s.pending_move_records.is_empty();
        let busy = busy || held || !s.pending_joint_bases.is_empty();
        Self { uid: s.uid, revision, doc, read_only, pending_moves, drawings: s.drawing_files.clone(), busy }
    }

    /// Whether `other` is the same tab as it was.
    fn same(&self, other: &TabVersion) -> bool {
        self.uid == other.uid
            && self.revision == other.revision
            && (Arc::ptr_eq(&self.doc, &other.doc) || self.doc == other.doc)
            && self.read_only == other.read_only
            && self.pending_moves == other.pending_moves
            && self.drawings == other.drawings
            && self.busy == other.busy
    }

    /// What the token binds of it.
    fn bound(&self) -> Value {
        json!([self.uid, self.revision.document_id, self.revision.revision, self.read_only, !self.pending_moves.is_empty(), self.busy])
    }
}

/// A design open in another tab, as the window gives it to a preview or a write: a copy of its session, every unsaved edit in it.
pub struct TabSnapshot {
    /// Its file, as it was opened.
    path: String,
    version: TabVersion,
    session: Session,
    /// It carries signature records, which a save of it would have to keep.
    signed: bool,
}

impl TabSnapshot {
    /// The tab `s`, which the window is changing when `busy`; none for a design without a file, which is no destination.
    pub fn of(s: &Session, busy: bool) -> Option<Self> {
        let path = s.path.clone()?;
        let mut session = s.scratch();
        session.path = Some(path.clone());
        Some(Self { path, version: TabVersion::of(s, busy), session, signed: s.provenance_chain.is_some() })
    }

    /// Why this tab can't be written there.
    fn refused(&self) -> Option<String> {
        let v = &self.version;
        let why = match () {
            () if v.read_only => "open read-only in a tab: Save As there first",
            () if !v.pending_moves.is_empty() => "its tab has moves not yet captured: finish them first",
            () if v.busy => "being changed in its tab, or not in Model: finish there and switch it to Model first",
            () => return None,
        };
        Some(why.to_owned())
    }
}

/// The values a write set in a design open in another tab, for the window to adopt there ([`adopt_link_values`]), with what it was
/// prepared from: its row's path, the facts of its file, who passed each value, and the digest of the design prepared.
pub struct TabEdit {
    path: String,
    version: TabVersion,
    session: Session,
    facts: FileFacts,
    from: BTreeMap<String, Vec<String>>,
    content: String,
}

impl TabEdit {
    /// The tab's session, by its uid.
    pub fn uid(&self) -> u64 {
        self.version.uid
    }
}

const TAB_CHANGED: &str = "the design changed in its tab during the write; preview again";

/// Adopt `edit` in its tab (`None`: closed), with whether the window is changing it, as one undo step there, when the tab is as the edit
/// was prepared from; else, or when the tab can't take it, that tab's row in `reply` is `failed` and nothing else changes: nothing records
/// a tab.
pub fn adopt_link_values(edit: TabEdit, tab: Option<(&mut Session, bool)>, reply: &mut Value) {
    let adopted = match tab {
        Some((tab, busy)) if edit.version.same(&TabVersion::of(tab, busy)) => {
            let selection = tab.selection.clone();
            let accepted = tab.accept_computed(edit.session).map_err(|e| format!("{TAB_CHANGED}: {e}"));
            tab.selection = selection;
            accepted
        }
        _ => Err(TAB_CHANGED.to_owned()),
    };
    if let Err(why) = adopted
        && let Some(row) = reply["files"].as_array_mut().into_iter().flatten().find(|row| row["path"] == edit.path.as_str())
    {
        row["state"] = json!(WriteState::Failed);
        row["detail"] = json!(why);
    }
}

/// Every preference that Preferences applies at once and [`prepare_plan`] reads: the one place where such a preference is added.
#[derive(PartialEq)]
struct Preferences {
    validation: solidcraft_kernel::Validation,
    largest_files: solidcraft_io::limits::FileLimits,
    largest_sketch: usize,
    heals: bool,
}

impl Preferences {
    fn of(s: &Session) -> Self {
        Self {
            validation: s.validation(),
            largest_files: solidcraft_io::limits::effective(),
            largest_sketch: solidcraft_sketch::limits::max_points(),
            heals: solidcraft_kernel::heals_tolerance_defects(),
        }
    }
}

fn stamp(name: &str) -> Option<FileStamp> {
    asked_of(Path::new(name));
    design_lock::stamp(name)
}

/// Whether a prepare goes on to its next file: asked before each, in every loop over files. What a cancelled one found is never used.
fn going<T>(_: &T) -> bool {
    !solidcraft_doc::progress::cancelled()
}

/// [`prepare_plan`], with its refusal of a choice set aside: tests.
#[cfg(test)]
fn prepare(s: &Session, request: &Request) -> Option<Plan> {
    prepare_plan(s, request, &[]).ok().flatten()
}

/// What writing `request` would do. It changes nothing, in this design or on disk. `None`: cancelled. A choice is refused before the file
/// it is for is prepared.
fn prepare_plan(s: &Session, request: &Request, given: &[TabSnapshot]) -> Result<Option<Plan>> {
    // Taken before anything is read.
    let (tabs, preferences, drawings) = (s.open_designs.files(), Preferences::of(s), s.drawing_files.clone());
    let (facts, mut saves, stamps, mut edits) = gather(s, request, &tabs, given).map_err(|why| bad(CMD, format!("`choices`: {why}")))?;
    let files: Vec<_> = decide(&facts)
        .into_iter()
        .map(|row| {
            let save = (row.state == WriteState::Ready).then(|| saves.remove(&row.path)).flatten();
            (row, save)
        })
        .collect();
    let design = s.design_token();
    let candidates: Vec<_> = facts.iter().map(|f| (&f.path, &f.digest)).collect();
    let rows: Vec<_> =
        files.iter().map(|(row, save)| (row, save.as_ref().map(|s| &s.content).or_else(|| edits.get(&row.path).map(|e| &e.content)))).collect();
    let given_bound: Vec<_> = given.iter().map(|tab| json!([tab.path, tab.version.bound()])).collect();
    // Which tab each tab row's values go to.
    let recipients: Vec<_> = edits.iter().map(|(path, edit)| (path, edit.version.uid)).collect();
    let bound = json!({"design": [design.document_id, design.revision, s.path], "tabs": tabs, "given": given_bound, "files": candidates,
        "request": request.given, "rows": rows, "recipients": recipients});
    let token = DesignLink::file_digest(&serde_json::to_vec(&bound).unwrap_or_default());
    cancel_before(usize::MAX);
    let (doc, path, choices, request) = (s.doc.clone(), s.path.clone(), request.choices.clone(), request.given.clone());
    let ready: BTreeSet<&String> = files.iter().filter(|(row, _)| row.tab && row.state == WriteState::Ready).map(|(row, _)| &row.path).collect();
    edits.retain(|path, _| ready.contains(path));
    let given = versions(given);
    let plan = Plan { files, token, request, choices, doc, design, path, tabs, given, edits, preferences, stamps, drawings };
    Ok((!solidcraft_doc::progress::cancelled()).then_some(plan))
}

/// Every fact about every design file this design reaches and every placement of it, and the saves of the files written, made at the
/// new values with the records of the files they record; with every stamp taken. Reads files; writes none. Why a choice is refused.
type Gathered = (Vec<FileFacts>, BTreeMap<String, Save>, Vec<(String, Option<FileStamp>)>, BTreeMap<String, TabEdit>);

fn gather(s: &Session, request: &Request, tabs: &[String], given: &[TabSnapshot]) -> std::result::Result<Gathered, String> {
    // This design's own file is never one of its rows (a design saved over a file it links): a link to it from a file closes a loop.
    let own = s.path.as_deref().and_then(opened_file);
    let open = tabs.iter().take_while(going).filter_map(|name| opened_file(name)).chain(own.clone()).collect();
    // The tabs given, by the file each leads to: two of one file are both said.
    let mut by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, tab) in given.iter().enumerate().take_while(going) {
        if let Some(file) = opened_file(&tab.path) {
            by_file.entry(file).or_default().push(i);
        }
    }
    let read = Given { open: &open, tabs: given, by_file: &by_file, listing: false };
    let (mut nodes, mut facts, edges, mut stamps) = read_all(&s.doc, s.path.as_deref(), &read, own.as_ref(), None);
    // What each tab given records and names in its live design, whatever its own row: two tabs of one file, or one that can't be written,
    // still hold their records. Its own backup is what its file was: a file this call would replace there is left out.
    let mut tab_names: Vec<(String, BTreeSet<String>)> = Vec::new();
    let backed = given.iter().filter_map(|tab| Some((opened_file(&tab.path)?, true))).chain(own.clone().map(|own| (own, false)));
    for (file, tab) in backed.take_while(going).collect::<Vec<_>>() {
        let backup = real(&solidcraft_io::backup_path(Path::new(&file)));
        for f in facts.iter_mut().filter(|f| !f.tab && (f.path == backup || f.backup.as_ref() == Some(&backup))) {
            let what = if f.path == backup { "this file" } else { "its backup" };
            let whose = if tab { format!("`{}`, open in a tab,", file_name(&file)) } else { "this design's file".to_owned() };
            f.tab_refused = Some(format!("the backup of {whose} is {what}"));
        }
    }
    for tab in given.iter().take_while(going) {
        let Some(file) = opened_file(&tab.path) else { continue };
        let doc = &tab.session.doc;
        let records = doc.links.values().filter(|l| l.is_design() && l.file_sha256.is_some()).filter_map(|l| linked_file(Some(&tab.path), &l.path));
        for child in records.collect::<Vec<_>>() {
            if let Some(f) = facts.iter_mut().find(|f| f.path == child && f.path != file && !f.tab) {
                f.tab_records = Some(f.tab_records.take().map_or_else(|| file.clone(), |was| was.min(file.clone())));
            }
        }
        let names = link_paths(doc).chain(tab.session.drawing_files.values().map(String::as_str));
        tab_names.push((file, names.filter_map(|name| linked_file(Some(&tab.path), name)).collect()));
    }
    // A choice names a file read and a link to it, before anything is prepared.
    for c in &request.choices {
        let file = facts.iter().position(|f| f.path == c.file).ok_or_else(|| format!("`{}` is no design file read here", file_name(&c.file)))?;
        let holds = |e: &&Edge| e.child == Some(file) && e.component == c.component && e.owner.map(|o| facts[o].path.clone()) == c.held_in;
        if !edges.iter().any(|e| holds(&e)) {
            let held = c.held_in.as_deref().map(|o| format!(" in `{}`", file_name(o))).unwrap_or_default();
            return Err(format!("component {}{held} links no `{}`", c.component, file_name(&c.file)));
        }
    }
    stamps.extend(facts.iter().filter_map(|f| f.seen.clone()));
    // What this design names: its links, its drawings' sources and the files of its drawings.
    let drawings = s.drawing_files.values().map(String::as_str);
    let linked = link_paths(&s.doc).chain(drawings).take_while(going).filter_map(|path| linked_file(s.path.as_deref(), path)).collect();
    let order = chains(&edges, &mut facts, own.as_deref());
    // The files of the chosen component: its file and every file below it.
    let mut below = vec![request.component.is_none(); facts.len()];
    let mut todo: Vec<usize> = edges.iter().filter(|e| e.owner.is_none() && Some(e.component) == request.component).filter_map(|e| e.child).collect();
    while let Some(at) = todo.pop() {
        if !std::mem::replace(&mut below[at], true) {
            todo.extend(edges.iter().filter(|e| e.owner == Some(at)).filter_map(|e| e.child));
        }
    }
    for ((f, node), below) in facts.iter_mut().zip(&nodes).zip(below) {
        f.chosen = request.chooses(&node.named, below);
    }
    prepare_each(s, &mut nodes, &mut facts, &edges, &order, &request.choices, given)?;
    name_backups(&linked, &tab_names, &mut facts);
    // Nor a backup that holds anything but a design.
    for f in facts.iter_mut().filter(|f| f.backup.is_some() && f.backup_named.is_none() && f.tab_refused.is_none() && !f.in_tab) {
        f.tab_refused = backup_kept(&solidcraft_io::backup_path(Path::new(&f.path)));
    }
    let saves = make_bytes(s, &mut nodes, &mut facts, &edges, &order);
    // Each tab's prepared design, with the version it was prepared from.
    let edits = facts
        .iter()
        .zip(&mut nodes)
        .filter(|(f, _)| f.tab)
        .filter_map(|(f, node)| {
            let tab = &given[node.tab?];
            let (session, content) = (node.prepared.take()?, node.content.take()?);
            let (path, version, facts, from) = (f.path.clone(), tab.version.clone(), f.clone(), passed_from(s, f));
            Some((path.clone(), TabEdit { path, version, session, facts, from, content }))
        })
        .collect();
    Ok((facts, saves, stamps, edits))
}

/// The digest of the design a tab was prepared as, encoded as a design container would hold it (with any images or files it keeps), on a copy: what the token binds of it. `None`: it can't be
/// encoded, and the tab is not written.
fn tab_content(session: &Session, path: &str) -> Option<String> {
    let mut copy = session.scratch();
    copy.path = Some(path.to_owned());
    let encoded = file::save_bytes(&mut copy, path, true).ok()?;
    content(&encoded.bytes, true).ok()
}

/// Each `ready` tab of `plan` prepared again from its snapshot now, `given`, in the call that adopts it: the edit adopted is made from the
/// tab as it is. False when one comes out otherwise than the preview's, or can't be prepared: nothing is written, and the preview is made
/// again.
fn fresh_tabs(s: &Session, plan: &mut Plan, given: &[TabSnapshot]) -> bool {
    plan.edits.values_mut().all(|edit| {
        // The tab previewed, and the only one open on its file.
        let open: Vec<&TabSnapshot> = given.iter().filter(|tab| opened_file(&tab.path).as_deref() == Some(edit.path.as_str())).collect();
        let [tab] = open[..] else { return false };
        if tab.version.uid != edit.version.uid {
            return false;
        }
        let (changes, builds) = (changes(&edit.facts), builds(&edit.facts));
        let (prepared, made) = prepare_tab(tab, &edit.facts, &changes, &builds, &edit.from, s.validation());
        match made.filter(|_| prepared.fails.is_none()) {
            Some((session, content)) if content == edit.content => {
                (edit.session, edit.version) = (session, tab.version.clone());
                true
            }
            _ => false,
        }
    })
}

/// What a read of a file is told of the tabs: the files open in a tab, the tabs given and, by file, which of them it is open in.
struct Given<'a> {
    open: &'a BTreeSet<String>,
    tabs: &'a [TabSnapshot],
    by_file: &'a BTreeMap<String, Vec<usize>>,
    /// A listing of the files' parameters (`parameters.all_designs`), which writes nothing: each name is refused as a link refuses it
    /// before the disk is asked anything, this design's link to its own file is an edge, the reads stop at [`MAX_LISTED_FILES`] and
    /// [`MAX_LISTED_BYTES`], and nothing only a write needs is asked (the backups, the names the files lead to, their own values).
    listing: bool,
}

/// The most files one listing reads, the most links it follows, and the most bytes it keeps in all: each file's, and what it expands to.
const MAX_LISTED_FILES: usize = 2000;
pub(super) const MAX_LISTED_LINKS: usize = 100_000;
const MAX_LISTED_BYTES: usize = 512 << 20;

/// Every design file this design reaches through design links, also through links that pass no values, each read once by its real path,
/// stamped just before; and each link. A file that can't be read has no links. The STEP and importer files the designs link are stamped:
/// a design saved without their bodies reads them back when it is opened.
fn read_all(
    design: &Document,
    path: Option<&str>,
    given: &Given,
    own: Option<&String>,
    mut ledger: Option<&mut all_designs::Ledger>,
) -> (Vec<Node>, Vec<FileFacts>, Vec<Edge>, Vec<(String, Option<FileStamp>)>) {
    let (mut nodes, mut facts, mut edges, mut stamps): (Vec<Node>, Vec<FileFacts>, Vec<Edge>, Vec<_>) = Default::default();
    let (mut read_bytes, cap) = (0usize, MAX_LISTED_BYTES);
    #[cfg(test)]
    let cap = LISTED_BYTES.with(std::cell::Cell::get).unwrap_or(cap);
    // A listing's one node for every file past its limits, which names none of them: what it keeps stays within them.
    let mut cut_off = None;
    // A file is one node by its real path, whatever refuses one of its names: a refusal is its placement's.
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut todo: Vec<Option<usize>> = vec![None];
    // A listing's first refusal of each file, which its other refused names keep instead of their own.
    let mut first_refusal: BTreeMap<Option<usize>, std::sync::Arc<str>> = BTreeMap::new();
    // The longest real spelling a name has resolved to: each name's work is reserved as long as that or its own spelling, whichever is
    // longer, and any more charged as it is made.
    let mut longest = 0;
    while let Some(owner) = todo.pop() {
        let links_left = if given.listing { MAX_LISTED_LINKS.saturating_sub(edges.len()) } else { usize::MAX };
        if !going(&owner) || links_left == 0 {
            break;
        }
        let from = owner.map(|o| facts[o].path.clone()).or_else(|| path.map(str::to_owned));
        let Some(doc) = owner.map_or(Some(design), |o| nodes[o].doc.as_ref()) else { continue };
        // Its path, its features by id and its links, each a step.
        if !all_designs::take(&mut ledger, (1 + from.as_ref().map_or(0, String::len) + doc.features.len() + doc.links.len()) as u64, 0) {
            break;
        }
        let mut followed = Vec::new();
        // Each feature by its id, the first of an id as `Document::feature` finds it, once for all of the design's links.
        let mut features = BTreeMap::new();
        doc.features.iter().filter(|_| !doc.links.is_empty()).for_each(|f| _ = features.entry(f.id).or_insert(f));
        // Only design links count toward a listing's links: it asks nothing of the others.
        let links = doc.links.iter().filter(|(_, l)| !l.path.is_empty() && (!given.listing || l.is_design()));
        for (component, link) in links.take(links_left).take_while(going) {
            if !link.is_design() {
                if !given.listing && refused(from.as_deref(), &link.path).is_none() {
                    let whole = absolute(&resolve(from.as_deref(), &link.path)).display().to_string();
                    stamps.push((whole.clone(), stamp(&whole)));
                }
                continue;
            }
            // What the name refuses is known from its text and the design, before the disk is asked anything about it; a placement
            // whose linked bodies are gone still names its file.
            let feature = features.get(&link.feature).filter(|f| f.component == *component).map(|f| &f.kind);
            let gone = !matches!(feature, Some(FeatureKind::Import { .. }));
            if !all_designs::take(&mut ledger, 1 + link.path.len() as u64, link.path.len()) {
                break;
            }
            followed.push((*component, link.path.clone(), link.feature, gone));
        }
        for (component, name, feature, gone) in followed.into_iter().take_while(going) {
            // A name is resolved, refused, made absolute and compared, each through its folder and the folder it is linked from.
            let reserved = (1 + from.as_ref().map_or(0, String::len) + name.len()).max(longest);
            if !all_designs::take(&mut ledger, 8 * reserved as u64, 0) {
                break;
            }
            let from = from.as_deref();
            // A listing refuses what a link refuses, both spellings, before anything else is asked.
            let refused_name = given.listing.then(|| super::link_refused(from, &name).err()).flatten().map(|e| e.to_string());
            let whole = absolute(&resolve(from, &name));
            let file = if refused_name.is_some() { Named::Refused(resolve(from, &name).display().to_string()) } else { named(from, &name) };
            let refused = refused_name
                .or_else(|| refused(from, &name))
                .or_else(|| gone.then(|| format!("its linked bodies (feature {feature}) are gone; break the link or insert the design again")));
            let refused: Option<std::sync::Arc<str>> = refused.map(Into::into);
            let named_otherwise = matches!(&file, Named::File(real) if *real != compared(&whole));
            let resolved = match &file {
                Named::File(p) | Named::Refused(p) => p.len(),
            };
            if !all_designs::take(&mut ledger, 8 * resolved.saturating_sub(reserved) as u64, 0) {
                break;
            }
            longest = longest.max(resolved);
            let child = match &file {
                Named::File(path) if Some(path) == own => {
                    if owner.is_none() && !given.listing {
                        continue;
                    }
                    stamps.extend((!given.listing).then(|| (whole.display().to_string(), stamp(&whole.display().to_string()))));
                    None
                }
                Named::File(path) | Named::Refused(path) => Some(match index.get(path) {
                    // Read now through a name that is not refused, when every name before it was.
                    Some(&at) if matches!(file, Named::File(_)) && matches!(nodes[at].named, Named::Refused(_)) => {
                        let refusals = facts[at].refusals;
                        let kept;
                        let node = read_node(given, &file, &whole, from, cap.saturating_sub(read_bytes), &mut ledger);
                        if all_designs::spent(&ledger) {
                            break;
                        }
                        (nodes[at], facts[at], kept) = node;
                        facts[at].refusals = refusals;
                        read_bytes = read_bytes.saturating_add(kept);
                        todo.push(Some(at));
                        at
                    }
                    Some(&at) => at,
                    None if given.listing && (nodes.len() >= MAX_LISTED_FILES || read_bytes >= cap) => *cut_off.get_or_insert_with(|| {
                        nodes.push(Node { named: file.clone(), read: None, doc: None, prepared: None, tab: None, content: None });
                        facts.push(FileFacts { cut: true, ..FileFacts::default() });
                        nodes.len() - 1
                    }),
                    None => {
                        let (node, f, kept) = read_node(given, &file, &whole, from, cap.saturating_sub(read_bytes), &mut ledger);
                        if all_designs::spent(&ledger) {
                            break;
                        }
                        read_bytes = read_bytes.saturating_add(kept);
                        index.insert(path.clone(), nodes.len());
                        todo.push(Some(nodes.len()));
                        nodes.push(node);
                        facts.push(f);
                        nodes.len() - 1
                    }
                }),
            };
            // A listing asks nothing more of a link's file by this name, and keeps one refusal of each file.
            let whole = if given.listing { PathBuf::new() } else { whole };
            let refused = match refused {
                Some(why) if given.listing => {
                    let kept = first_refusal.entry(child).or_insert_with(|| why.clone()).clone();
                    if std::sync::Arc::ptr_eq(&kept, &why) && !all_designs::take(&mut ledger, 0, why.len()) {
                        break;
                    }
                    if let Some(c) = child.and_then(|c| facts.get_mut(c)) {
                        c.refusals = c.refusals.saturating_add(1);
                    }
                    Some(kept)
                }
                other => other,
            };
            edges.push(Edge { owner, component, child, whole, refused, named_otherwise });
        }
    }
    (nodes, facts, edges, stamps)
}

/// The facts of one file, from one read of it through `whole`, the name the design at `from` links it by (its stamp taken just before),
/// and that read. A design open in a tab given is read from that tab: its values, its links and what they pass are the tab's; its bytes on
/// disk are read for what the links that record them compare. A listing keeps no file past `left` bytes, counted with what it expands to: one
/// whose stamp says it is larger is not read, one that expands past is not read as a design, and either is cut off. With the bytes it
/// keeps: all that are left once one is cut off, so that no other file is read.
fn read_node(
    given: &Given,
    file: &Named,
    whole: &Path,
    from: Option<&str>,
    left: usize,
    ledger: &mut Option<&mut all_designs::Ledger>,
) -> (Node, FileFacts, usize) {
    let path = match file {
        Named::File(path) | Named::Refused(path) => path.clone(),
    };
    // A refused name is never read.
    let reads = matches!(file, Named::File(_));
    let off = |named: Named, path: String| {
        let node = Node { named, read: None, doc: None, prepared: None, tab: None, content: None };
        (node, FileFacts { path, cut: true, ..FileFacts::default() }, usize::MAX)
    };
    // A listing keeps its path five times (its facts, its node, its index, its read and its stamp), as the reply writes it, then asks
    // the disk for its stamp. One past the listing's limits keeps nothing of it.
    if !all_designs::take(ledger, 1 + (path.len() + whole.as_os_str().len()) as u64, 5 * all_designs::sized(&[&path]).max(whole.as_os_str().len())) {
        return off(Named::Refused(String::new()), String::new());
    }
    let seen = reads.then(|| {
        let name = whole.display().to_string();
        let then = stamp(&name);
        (name, then)
    });
    let cut = |path| off(file.clone(), path);
    if given.listing && seen.as_ref().and_then(|(_, then)| then.as_ref()).is_some_and(|then| then.len > left as u64) {
        return cut(path);
    }
    // The read is charged first all it may read, the work left within the listing's bytes, and given back what it did not read: all when
    // it is refused before it is read. A file there that can't be read uses up the rest: the listing stops after it.
    let within = match given.listing {
        true => usize::try_from(all_designs::left(ledger)).unwrap_or(usize::MAX).min(left),
        false => usize::MAX,
    };
    if reads && !all_designs::take(ledger, within as u64, 0) {
        return cut(path);
    }
    let mut missing = false;
    let read = reads.then(|| {
        // A listing says which file it is reading.
        if given.listing {
            solidcraft_doc::progress::item(Some((&Path::new(&path).file_name().map_or(path.clone(), |n| n.to_string_lossy().into_owned()), 0, 0)));
        }
        asked_of(whole);
        let (read, gone) = super::read_link_kind(whole, from, false, within);
        missing = gone;
        read.map_err(|e| e.to_string())
    });
    // Past the work left, the listing stops; past its bytes, the file is cut off.
    if matches!(&read, Some(Err(why)) if why == super::super::design_link::PAST_WITHIN) {
        if within < left {
            all_designs::take(ledger, u64::MAX, 0);
        }
        return cut(path);
    }
    let bytes = read.as_ref().and_then(|read| read.as_ref().ok());
    let exists = seen.as_ref().is_some_and(|(_, then)| then.is_some());
    // Refused before a byte is read: no file there, or none that is a regular file or a design. Any other failure may have read some.
    let pre_read = |why: &String| why.ends_with(": not a regular file") || why.ends_with(&format!(": not a .{} design", solidcraft_io::DESIGN_EXT));
    let before = missing || (!exists && matches!(&read, Some(Err(why)) if pre_read(why)));
    let unread = bytes.map_or(if before { within } else { 0 }, |b| within.saturating_sub(b.len()));
    all_designs::give(ledger, if reads { unread as u64 } else { 0 });
    if reads && bytes.is_none() && !before && exists {
        let rest = all_designs::left(ledger);
        all_designs::take(ledger, rest, 0);
    }
    // Then, before it is decoded, what it expands to, read from its directory within its bytes.
    if given.listing && !all_designs::take(ledger, bytes.map_or(0, |b| b.len() as u64), 0) {
        return cut(path);
    }
    // Kept within the listing's bytes as it all expands; decoded, and copied after, as its bytes and its design without its saved model.
    let (all, expanded) = bytes.filter(|_| given.listing).map_or((0, 0), |b| solidcraft_io::design_expanded_sizes(b));
    let kept = if given.listing { bytes.map_or(0, |bytes| bytes.len().saturating_add(all.try_into().unwrap_or(usize::MAX))) } else { 0 };
    if kept > left || (given.listing && !all_designs::take(ledger, expanded.saturating_add(bytes.map_or(0, |b| b.len() as u64)), 0)) {
        return cut(path);
    }
    // A listing digests what it needs of a file as its links ask.
    let digest = bytes.filter(|_| !given.listing).map(|bytes| DesignLink::file_digest(bytes));
    let doc = bytes.map(|bytes| super::read_document(Path::new(&path), bytes, false).map(|(doc, _)| doc).map_err(|e| e.to_string()));
    let unreadable = match (&read, &doc) {
        (Some(Err(why)), _) | (_, Some(Err(why))) => Some(why.clone()),
        _ => None,
    };
    let mut doc = doc.and_then(std::result::Result::ok);
    let disk = seen.as_ref().and_then(|(_, then)| *then);
    let mut f = FileFacts { digest, seen, missing, expanded, ..FileFacts::default() };
    let mut carries = !given.listing && bytes.is_some_and(|bytes| signed(bytes));
    // Its own links and its drawings' sources, as it names them: a tab's file as saved still names them too.
    let names = |doc: &Document| -> BTreeSet<String> { link_paths(doc).filter_map(|name| linked_file(Some(&path), name)).collect() };
    let saved_names = doc.as_ref().filter(|_| !given.listing).map(names).unwrap_or_default();
    let tabs = if reads { given.by_file.get(&path).map_or(&[][..], Vec::as_slice) } else { &[] };
    let tab = match tabs {
        [] => None,
        [one] => {
            let tab = &given.tabs[*one];
            // Its file on disk is still read: a tab whose file can't be read, or read as a design, can't have its links' records checked.
            (doc, carries) = (Some((*tab.session.doc).clone()), carries || tab.signed);
            f.tab_refused = tab.refused();
            f.tab = f.tab_refused.is_none();
            Some(*one)
        }
        _ => {
            f.tab_refused = Some("open in two tabs: close one".to_owned());
            None
        }
    };
    // A write replaces the file and its backup; a tab's are not replaced.
    if reads && tabs.is_empty() && !given.listing {
        let backup = real(&solidcraft_io::backup_path(Path::new(&path)));
        f.in_tab = given.open.contains(&path) || given.open.contains(&backup);
        f.backup = Some(backup);
    }
    if reads && !given.listing {
        f.names = doc.as_ref().map(names).unwrap_or_default();
        f.names.extend(saved_names);
    }
    if let Some(doc) = doc.as_ref().filter(|_| !given.listing) {
        f.newer = doc.newer_file.is_some() || doc.drawings.iter().any(|drawing| drawing.newer_file.is_some());
        f.signed = carries;
        f.own = doc.own_parameter_values();
        let driven = |name: &str| {
            let drives = |effect: &_| matches!(effect, solidcraft_doc::config::RuleEffect::DriveParameter { parameter, .. } if parameter == name);
            doc.configs.rules.iter().any(|r| r.enabled && drives(&r.effect))
        };
        for p in &doc.params {
            if settable(doc, p) {
                if solidcraft_doc::expr::is_literal(&p.expr) && !driven(&p.name) {
                    f.writable.insert(p.name.clone());
                }
            } else if !p.model {
                f.text.insert(p.name.clone());
            }
        }
        f.text.extend(doc.text_params.iter().map(|t| t.name.clone()));
    }
    if given.listing && !all_designs::take(ledger, 0, unreadable.as_ref().map_or(0, String::len)) {
        return cut(path);
    }
    (f.path, f.unreadable) = (path, unreadable);
    let read = read.and_then(std::result::Result::ok).map(|bytes| Read { file: whole.to_path_buf(), bytes, disk });
    (Node { named: file.clone(), read, doc, prepared: None, tab, content: None }, f, kept)
}

/// Why a save must not replace `backup`: it holds anything but a design, or can't be read. None is there to replace, or it is a design,
/// which the names read here protect.
fn backup_kept(backup: &Path) -> Option<String> {
    let name = || file_name(&backup.display().to_string());
    match solidcraft_io::vfs::read(&backup.display().to_string(), solidcraft_io::limits::max_design_bytes()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && no_entry(backup) => None,
        Err(e) => Some(format!("its backup `{}` can't be read ({e}): move it first", name())),
        Ok(bytes) => {
            super::read_document(backup, &bytes, false).is_err().then(|| format!("its backup `{}` is not a design file: move it first", name()))
        }
    }
}

/// Whether no directory entry is at `path`, not following a symlink: only "not found" says so (tests: a name no system takes fails).
fn no_entry(path: &Path) -> bool {
    #[cfg(test)]
    let path = if FAIL_LOOKUP.with(std::cell::Cell::get) { Path::new("\0") } else { path };
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Marks each file in a loop of links (one that links a file that links it back, at any level, this design's own file too) and each file
/// deeper below this design than linked designs drive each other ([`MAX_DEPTH`]), with the drive's words; and gives an order that puts
/// every file that links another before it, the files in a loop last. The level of a file is its longest chain of links from this design.
fn chains(edges: &[Edge], facts: &mut [FileFacts], own: Option<&str>) -> Vec<usize> {
    let n = facts.len();
    // `n` stands for this design.
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
    for e in edges {
        out[e.owner.unwrap_or(n)].push(e.child.unwrap_or(n));
    }
    let names: Vec<String> = facts.iter().map(|f| file_name(&f.path)).chain([own.map_or_else(|| "this design".to_owned(), file_name)]).collect();
    let mut looped = vec![false; n];
    for start in 0..n {
        // The shortest way back from `start` to itself or to this design, which reaches every file.
        let mut from: BTreeMap<usize, usize> = BTreeMap::new();
        let mut todo = std::collections::VecDeque::from([start]);
        let mut back = None;
        while let Some(at) = todo.pop_front() {
            if let Some(&end) = out[at].iter().find(|&&c| c == start || c == n) {
                back = Some((at, end));
                break;
            }
            for &c in &out[at] {
                if c != start && !from.contains_key(&c) {
                    from.insert(c, at);
                    todo.push_back(c);
                }
            }
        }
        let Some((mut at, end)) = back else { continue };
        let mut way = vec![end, at];
        while at != start {
            at = from[&at];
            way.push(at);
        }
        if end == n {
            way.push(n);
        }
        way.reverse();
        looped[start] = true;
        let way: Vec<String> = way.into_iter().map(|at| format!("`{}`", names[at])).collect();
        facts[start].chain = Some(format!("its design links back to one that links it ({})", way.join(" → ")));
    }
    // Owners first over the links outside loops, each file's level the longest chain to it.
    let mut owners = vec![0usize; n];
    for e in edges.iter().filter(|e| e.owner.is_some_and(|o| !looped[o])) {
        if let Some(c) = e.child.filter(|&c| !looped[c] && Some(c) != e.owner) {
            owners[c] += 1;
        }
    }
    let mut level = vec![0u32; n];
    let mut ready: Vec<usize> = (0..n).filter(|&i| !looped[i] && owners[i] == 0).collect();
    for e in edges.iter().filter(|e| e.owner.is_none()) {
        if let Some(c) = e.child {
            level[c] = 1;
        }
    }
    let mut order = Vec::with_capacity(n);
    while let Some(at) = ready.pop() {
        order.push(at);
        for e in edges.iter().filter(|e| e.owner == Some(at)) {
            let Some(c) = e.child.filter(|&c| !looped[c] && c != at) else { continue };
            level[c] = level[c].max(level[at].saturating_add(1));
            owners[c] -= 1;
            if owners[c] == 0 {
                ready.push(c);
            }
        }
    }
    for (f, level) in facts.iter_mut().zip(&level) {
        if *level > MAX_DEPTH && f.chain.is_none() {
            f.chain = Some(format!("linked designs drive each other more than {MAX_DEPTH} deep: check that no design links one that links it back"));
        }
    }
    let placed: BTreeSet<usize> = order.iter().copied().collect();
    order.extend((0..n).filter(|i| !placed.contains(i)));
    order
}

/// Every file that links another before it: each placement's facts, what it asks taken from the design that holds it as that design
/// will be written (prepared at its new values, else as read), then the file prepared at its new values when nothing stops it and every
/// file that records it may still be written. A choice for a file is taken as its placements are known, and refused, before it is
/// prepared, when it settles nothing ([`choice_refused`]).
fn prepare_each(
    s: &Session,
    nodes: &mut [Node],
    facts: &mut [FileFacts],
    edges: &[Edge],
    order: &[usize],
    choices: &[Choice],
    given: &[TabSnapshot],
) -> std::result::Result<(), String> {
    let mut possible = vec![false; facts.len()];
    for &at in order.iter().take_while(going) {
        let placed: Vec<(&Edge, PlacementFacts)> =
            edges.iter().filter(|e| e.child == Some(at)).filter_map(|e| Some((e, placement_facts(s, nodes, facts, e, at)?))).collect();
        // No file records a tab; a tab takes in no file written here.
        let free =
            facts[at].tab || (facts[at].tab_records.is_none() && placed.iter().all(|(e, p)| !p.records || e.owner.is_none_or(|o| possible[o])));
        let f = &mut facts[at];
        f.placements = placed.into_iter().map(|(_, p)| p).collect();
        f.choice = choices.iter().find(|c| c.file == f.path).map(|c| (c.held_in.clone(), c.component));
        if let Some(why) = choice_refused(f) {
            return Err(why);
        }
        if needs_preparing(f) && free {
            let (changes, builds, from) = (changes(f), builds(f), passed_from(s, f));
            let made = match (nodes[at].tab.filter(|_| f.tab), &nodes[at].read) {
                (Some(tab), _) => {
                    let (prepared, made) = prepare_tab(&given[tab], f, &changes, &builds, &from, s.validation());
                    let (session, content) = made.unzip();
                    nodes[at].content = content;
                    Some((prepared, session))
                }
                (None, Some(read)) => Some(prepare_file(read, &changes, &builds, &from, s.validation())),
                (None, None) => None,
            };
            if let Some((prepared, session)) = made {
                f.prepared = Some(prepared);
                nodes[at].prepared = session;
            }
        }
        possible[at] = !f.tab && free && reasons_before_preparing(f).is_empty() && f.prepared.as_ref().is_none_or(|p| p.fails.is_none());
    }
    Ok(())
}

/// The facts of the placement `e` of the file `at`, from the design that holds it as that design will be written.
fn placement_facts(s: &Session, nodes: &[Node], facts: &[FileFacts], e: &Edge, at: usize) -> Option<PlacementFacts> {
    let owner: &Document = match e.owner {
        None => &s.doc,
        Some(o) => nodes[o].prepared.as_ref().map(|s| &*s.doc).or(nodes[o].doc.as_ref())?,
    };
    let link = owner.links.get(&e.component)?;
    let (node, f) = (&nodes[at], &facts[at]);
    let bytes = node.read.as_ref().map(|read| &read.bytes);
    let as_read = link.file_sha256.as_ref().map(|_| bytes.is_some_and(|bytes| super::link_holds(link, bytes)));
    let records = link.file_sha256.is_some();
    // A link that keeps its design's components takes a change to the file only by Update Links, which builds them again.
    let tree = (link.tree.is_some() && records).then(|| "it keeps its design's components, which only Update Links takes in".to_owned());
    Some(PlacementFacts {
        component: e.component,
        name: owner.components.iter().find(|c| c.id == e.component).map_or_else(|| e.component.to_string(), |c| c.name.clone()),
        owner: e.owner.map(|o| facts[o].path.clone()),
        linked: e.whole.display().to_string(),
        refused: e.refused.as_deref().map(str::to_owned),
        kept: kept(owner, link, as_read, f.unreadable.as_deref(), node.doc.as_ref()).or(tree),
        as_read,
        named_otherwise: e.named_otherwise,
        configuration: link.configuration.is_some(),
        asked: if owner.link_passes_values(e.component) { link.parameters.clone() } else { Default::default() },
        builds_with: link.parameters.clone(),
        records,
    })
}

/// Who names each file's backup, which its save replaces, among every design read here: this design (`design`: the files its links and
/// its drawings' sources lead to), the file itself, then the other files in path order, whatever their rows; each name as the design
/// that holds it makes it whole. Names are compared, so a file reached under another name (a link to it, another spelling) is not found,
/// and a font file a sketch text reads is not asked.
fn name_backups(design: &BTreeSet<String>, tabs: &[(String, BTreeSet<String>)], facts: &mut [FileFacts]) {
    let names: Vec<(String, BTreeSet<String>)> = facts.iter().map(|f| (f.path.clone(), f.names.clone())).chain(tabs.iter().cloned()).collect();
    for f in facts.iter_mut() {
        let Some(backup) = &f.backup else { continue };
        let by = |(path, _): &&(String, BTreeSet<String>)| match path == &f.path {
            true => "it links itself".to_string(),
            false => format!("`{}` links", Path::new(path).file_name().unwrap_or_default().to_string_lossy()),
        };
        let other = names.iter().filter(|(_, names)| names.contains(backup)).min_by_key(|(path, _)| *path != f.path);
        f.backup_named = design.contains(backup).then(|| "this design links".to_string()).or_else(|| other.as_ref().map(by));
    }
}

/// Whether the design file `bytes` carries signature records (only a container can), valid or not.
fn signed(bytes: &[u8]) -> bool {
    solidcraft_io::DesignContainerReader::new(std::io::Cursor::new(bytes)).is_ok_and(|reader| reader.has_provenance())
}

/// Why `link`, held by the design `owner`, does not have bodies made with the values it passes now, in the words a value edit has for
/// it; `None` when it does. A link that keeps no list of its design's parameters (an older one) is compared with the ones in `doc`, its
/// file as read.
fn kept(owner: &Document, link: &DesignLink, as_read: Option<bool>, unreadable: Option<&str>, doc: Option<&Document>) -> Option<String> {
    let seen = match (unreadable, as_read) {
        (Some(_), _) => FileSeen::Missing,
        (None, Some(true)) => FileSeen::Current,
        (None, Some(false)) => FileSeen::Changed,
        (None, None) => FileSeen::Unchecked,
    };
    let mut link = link.clone();
    if let Some(doc) = doc.filter(|_| link.parameter_units.is_empty() && seen == FileSeen::Current) {
        link.parameter_units = doc.params.iter().filter(|p| settable(doc, p)).map(|p| (p.name.clone(), p.unit.clone())).collect();
    }
    let facts = link_facts_in(owner, &link, seen);
    if facts.passes_other_values == Ok(false) && !facts.new_match {
        return None;
    }
    Some(match facts.bodies_reasons().next()? {
        BodiesReason::FileMissing => unreadable.unwrap_or_default().to_owned(),
        BodiesReason::NotChecked => "it has no record of what it last read; Update Links reads it".into(),
        BodiesReason::FileChanged => "its file changed since this design last read it; Update Links takes in the change".into(),
        BodiesReason::Expression(why) => why,
        BodiesReason::OtherValues | BodiesReason::NewMatch => "its bodies were made with other values than this design passes it now".into(),
    })
}

/// `read` opened as `doc.open` opens it: what its read-back said, or a feature that fails, is why it is not written.
fn opened(read: &Read, validation: solidcraft_kernel::Validation) -> std::result::Result<Session, String> {
    asked_of(&read.file);
    let (session, said) =
        file::opened_from_bytes(&read.file.display().to_string(), &read.bytes, read.disk, validation, true).map_err(|e| e.to_string())?;
    if let Some(said) = said.first() {
        return Err(format!("{said}: run Update Links in it before writing values"));
    }
    failing(&session).map_or(Ok(session), Err)
}

/// The first feature of `s` that fails, said.
fn failing(s: &Session) -> Option<String> {
    s.model.results.iter().find_map(|r| {
        let name = s.doc.feature(r.id).map_or_else(|| r.id.to_string(), |f| f.name.clone());
        Some(format!("feature {name} fails: {}", r.error.as_ref()?))
    })
}

/// One set of values the placements of a file build it with: whether a generator's placement (which asks none) does, whether what it
/// asks is checked against the file as written (not for a placement aside of the chosen side, which asks other values by design), and
/// the first placement that does, as a reason says it.
type Build = (Vec<(String, String)>, bool, bool, String);

/// Each set of values the placements of `f` build it with, once; none for a placement that passes none.
fn builds(f: &FileFacts) -> Vec<Build> {
    let mut sets: BTreeMap<(Vec<(String, String)>, bool, bool), String> = BTreeMap::new();
    for (p, aside) in f.placements.iter().zip(aside(f, &sides(f))).filter(|(p, _)| !p.builds_with.is_empty()) {
        sets.entry((p.builds_with.clone().into_iter().collect(), p.asked.is_empty(), !aside)).or_insert_with(|| who(p));
    }
    sets.into_iter().map(|((set, generator, checked), who)| (set, generator, checked, who)).collect()
}

/// The designs that pass each parameter of `f`: for each placement that asks a value of it, the name of the design that holds the
/// placement (its file's name without the extension; the open design's file, or its name when it has none), sorted, each once.
fn passed_from(s: &Session, f: &FileFacts) -> BTreeMap<String, Vec<String>> {
    let stem = |path: &str| Path::new(path).file_stem().map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned());
    let open = s.path.as_deref().map_or_else(|| s.doc.name.clone(), stem);
    let mut from: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (p, asks) in f.placements.iter().zip(asks(f)) {
        let owner = p.owner.as_deref().map_or_else(|| open.clone(), stem);
        for (name, _) in asks {
            from.entry(name.clone()).or_default().insert(owner.clone());
        }
    }
    from.into_iter().map(|(name, owners)| (name, owners.into_iter().collect())).collect()
}

/// Why a placement builds `doc`, a file as it would be written, differently, for each set of values in `builds`. As a link
/// build does: the values it passes (a generator's too) within the limits the part declares, with its rules' drives and suppressions
/// (`set_parameters_within_limits`), which the file's own edit runs only for a rule enforced on edit. It differs when its rules change
/// the build of the same values set without them, when a generator's placement, which asks nothing, sets other values, or when the values
/// it asks evaluate other than the file's (`NotAsPassed` holds them only to 1e-9, and passes text over). A placement aside of the chosen
/// side is held to the first two, and named.
fn builds_differently(doc: &Document, builds: &[Build]) -> Option<String> {
    builds.iter().find_map(|(pairs, generator, checked, who)| {
        let (mut as_link, mut as_asked) = (doc.clone(), doc.clone());
        let trace = match as_link.set_parameters_within_limits(pairs).and_then(|trace| as_asked.change_params_atomic(pairs).map(|()| trace)) {
            Ok(trace) => trace,
            Err(e) if *checked => return Some(format!("its placements could not build it with these values: {e}")),
            Err(e) => return Some(format!("{who} could not build it with the values it asks: {e}")),
        };
        let drives = |t: &&RuleTrace| t.matched && matches!(t.effect, RuleEffect::DriveParameter { .. } | RuleEffect::DriveSuppression { .. });
        let rules: Vec<String> = trace.iter().filter(drives).map(|t| format!("rule `{}`", t.name)).collect();
        let cause = if as_link != as_asked {
            rules.join(", ") + " changes it"
        } else if !*checked {
            return None;
        } else if *generator && as_asked != *doc {
            "a generator's placement passes it other values".into()
        } else {
            format!("with the values a placement asks, `{}` is other than it would be written", value_differs(&as_asked, doc)?)
        };
        let by = if *checked { "a placement" } else { who };
        Some(format!("{by} builds it differently from how it would be written: {cause}"))
    })
}

/// The first parameter `a` evaluates other than `b` does, the user's before a feature's: a number beyond a relative 1e-12, which a unit's
/// round trip stays within, or a text at all.
fn value_differs(a: &Document, b: &Document) -> Option<String> {
    let (ours, theirs) = (a.param_values().0, b.param_values().0);
    let near = |x: &solidcraft_doc::expr::Value, y: &solidcraft_doc::expr::Value| {
        (x.len, x.ang, x.mass) == (y.len, y.ang, y.mass) && (x.v - y.v).abs() <= 1e-12 * x.v.abs().max(y.v.abs())
    };
    let differs = |name: &&String| ours.get(*name).is_some_and(|x| theirs.get(*name).is_none_or(|y| !near(x, y)));
    let numbers = a.params.iter().filter(|p| !p.model).map(|p| &p.name).chain(ours.keys()).find(differs);
    // One pass by name, linear: a literal text compared as it stands, only a built one evaluated.
    let their_texts: BTreeMap<_, _> = b.text_params.iter().map(|t| (t.name.as_str(), t)).collect();
    let evaluated = |name: &String| a.text_value(name, &ours).ok() != b.text_value(name, &theirs).ok();
    let literal =
        |t: &&solidcraft_doc::text_params::TextParam| their_texts.get(t.name.as_str()).filter(|u| !t.built && !u.built).map(|u| u.text != t.text);
    let texts = || a.text_params.iter().find(|t| literal(t).unwrap_or_else(|| evaluated(&t.name))).map(|t| &t.name);
    numbers.or_else(texts).cloned()
}

/// `read` prepared in memory at the values `changes` gives it.
fn prepare_file(
    read: &Read,
    changes: &[WriteChange],
    builds: &[Build],
    from: &BTreeMap<String, Vec<String>>,
    validation: solidcraft_kernel::Validation,
) -> (Prepared, Option<Session>) {
    match opened(read, validation) {
        Ok(session) => prepared_at(session, &read.file.display().to_string(), changes, builds, from, None),
        Err(why) => (Prepared { fails: Some(why), ..Prepared::default() }, None),
    }
}

/// The design open in the tab `tab` prepared at the values `changes` gives it, on a copy of its session that holds every unsaved edit
/// in it, as one undo step there. As a file's, but for what only bytes can show; and every placement on another side of a choice must
/// build it, as its file's own owners would.
fn prepare_tab(
    tab: &TabSnapshot,
    f: &FileFacts,
    changes: &[WriteChange],
    builds: &[Build],
    from: &BTreeMap<String, Vec<String>>,
    validation: solidcraft_kernel::Validation,
) -> (Prepared, Option<(Session, String)>) {
    let mut session = tab.session.scratch();
    session.path = Some(tab.path.clone());
    session.set_validation(validation);
    let (mut prepared, session) = prepared_at(session, &tab.path, changes, builds, from, Some(f));
    let Some(session) = session else { return (prepared, None) };
    match tab_content(&session, &tab.path) {
        Some(content) => (prepared, Some((session, content))),
        None => {
            prepared.fails = Some("its design at the new values could not be encoded to compare it with the preview".to_owned());
            (prepared, None)
        }
    }
}

/// `session` (the design at `path`) set to the values `changes` gives it, with every check a file prepared at them gets; `tab`: the
/// facts of a tab, whose placements on another side are built here too.
fn prepared_at(
    mut session: Session,
    path: &str,
    changes: &[WriteChange],
    builds: &[Build],
    from: &BTreeMap<String, Vec<String>>,
    tab: Option<&FileFacts>,
) -> (Prepared, Option<Session>) {
    let set: serde_json::Map<String, Value> = changes.iter().map(|c| (c.name.clone(), Value::String(c.new.clone()))).collect();
    let (changed, kept) =
        collect_kept(|| with_own_report(|| crate::frames::apart(|| session.execute("parameters.change", &json!({"changes": set})))));
    let refused = || builds_differently(&session.doc, builds);
    // A link builds only a design with a solid body: the file's own edit can suppress its last one (a rule that reads a value changed).
    let bodiless = || super::session_bodies(&session, path, false, false).err().map(|e| e.to_string());
    let aside = || tab.and_then(|f| aside_bodies(&session, path, f).err());
    let fails = changed
        .err()
        .map(|e| e.to_string())
        .or_else(|| kept.into_iter().next())
        .or_else(|| failing(&session))
        .or_else(bodiless)
        .or_else(refused)
        .or_else(aside);
    // After the change, which takes away what an earlier write set: each parameter written now names who passed its value.
    for c in changes.iter().filter(|_| fails.is_none()) {
        if let Some(owners) = from.get(&c.name) {
            session.doc_mut().written_from.insert(c.name.clone(), owners.clone());
        }
    }
    let evaluated = session.doc.own_parameter_values();
    #[cfg(test)]
    assert!(!PANIC_PREPARING.with(std::cell::Cell::get), "a test's panic");
    #[cfg(test)]
    if ALTER_PREPARED.with(std::cell::Cell::get) {
        session.doc_mut().name.push('2');
    }
    let session = fails.is_none().then_some(session);
    (Prepared { fails, evaluated }, session)
}

/// The saves of the files in the write set, each file before the files that record it: its design (prepared, or opened as read when it
/// only has records to write), holding each file it records as that file is saved ([`hold_as_written`]), then its bytes. A file whose
/// bytes can't be made gets that as a fact (`late`), and the set is worked out again from the start; each time one more file leaves it,
/// so this ends.
fn make_bytes(s: &Session, nodes: &mut [Node], facts: &mut [FileFacts], edges: &[Edge], order: &[usize]) -> BTreeMap<String, Save> {
    let index: BTreeMap<String, usize> = facts.iter().enumerate().map(|(i, f)| (f.path.clone(), i)).collect();
    // Each prepared design as prepared, which a round after a late fact starts from again.
    let base: Vec<Option<Arc<Document>>> = nodes.iter().map(|n| n.prepared.as_ref().map(|s| s.doc.clone())).collect();
    loop {
        let set: BTreeSet<usize> =
            decide(facts).into_iter().filter(|row| row.state == WriteState::Ready).filter_map(|row| index.get(&row.path).copied()).collect();
        let mut saves: BTreeMap<usize, Save> = BTreeMap::new();
        let mut late = None;
        // A tab is written in its tab: it has no bytes.
        let files: Vec<usize> = order.iter().rev().copied().filter(|at| set.contains(at) && !facts[*at].tab).collect();
        for at in files {
            if !going(&at) {
                return BTreeMap::new();
            }
            match save_of(s, nodes, facts, edges, &base, &saves, &set, at) {
                Ok(save) => {
                    saves.insert(at, save);
                }
                Err(not) => {
                    late = Some(not);
                    break;
                }
            }
        }
        if late.is_none() {
            late = held_here(s, facts, order, &saves);
        }
        match late {
            Some((at, reason)) => {
                facts[at].late = Some(reason);
                // The prepared designs go back, to start again from.
                for (done, save) in saves {
                    if facts[done].prepared.is_some() {
                        nodes[done].prepared = Some(save.session);
                    }
                }
            }
            None => return saves.into_iter().map(|(at, save)| (facts[at].path.clone(), save)).collect(),
        }
    }
}

/// The save of the file `at` in the write set `set`, once every file it records there is in `saves`; or the file that is not written
/// (`at`, or a file it records that it can't hold as that file is saved, [`taken_only`]) and why. What is saved is the design compared.
#[allow(clippy::too_many_arguments)]
fn save_of(
    s: &Session,
    nodes: &mut [Node],
    facts: &[FileFacts],
    edges: &[Edge],
    base: &[Option<Arc<Document>>],
    saves: &BTreeMap<usize, Save>,
    set: &BTreeSet<usize>,
    at: usize,
) -> std::result::Result<Save, (usize, Reason)> {
    let rebuilds = |why: String| (at, (WriteReason::DoesNotRebuild, why));
    let read = nodes[at].read.as_ref().ok_or_else(|| rebuilds("it was not read".to_owned()))?;
    let mut session = match nodes[at].prepared.take() {
        Some(mut session) => {
            if let Some(base) = base[at].as_ref().filter(|base| !Arc::ptr_eq(base, &session.doc)) {
                session.doc = base.clone();
                session.refresh();
            }
            session
        }
        None => opened(read, s.validation()).map_err(rebuilds)?,
    };
    let path = read.file.display().to_string();
    let container = solidcraft_io::is_design_container(&read.bytes);
    let written: Vec<_> = edges
        .iter()
        .filter(|e| e.owner == Some(at))
        .filter_map(|e| {
            let child = e.child.filter(|c| set.contains(c))?;
            let save = saves.get(&child)?;
            let bodies = match save.aside.get(&(Some(facts[at].path.clone()), e.component)) {
                Some(aside) => aside.as_ref()?,
                None => save.bodies.as_ref()?,
            };
            Some((child, (e.component, e.whole.clone(), copy(bodies), save.digest.clone(), save.session.doc.clone())))
        })
        .collect();
    let who = format!("`{}`", file_name(&facts[at].path));
    let made = take_in(&mut session, written, &who)
        .and_then(|()| failing(&session).map_or(Ok(()), |why| Err(rebuilds(why))))
        // As each placement builds it, a file saved only to record a written child too.
        .and_then(|()| builds_differently(&session.doc, &builds(&facts[at])).map_or(Ok(()), |why| Err(rebuilds(why))))
        .and_then(|()| file::save_bytes(&mut session, &path, container).map_err(|e| rebuilds(e.to_string())))
        .and_then(|encoded| Ok((content(&encoded.bytes, container).map_err(|e| rebuilds(e.to_string()))?, encoded)))
        .and_then(|made| {
            let compared = crate::as_saved(&session.doc, &session.visibility, &session.dimension_values);
            read_back(&path, &made.1.bytes, &compared).map_or(Ok(made), |why| Err(rebuilds(why)))
        })
        .and_then(|made| unbuilt(&path, &made.1.bytes, s.validation()).map_or(Ok(made), |why| Err(rebuilds(why))))
        .and_then(|made| {
            // Its bodies as it is saved, for the designs that record it.
            let recorded = facts[at].placements.iter().any(|p| p.records);
            let bodies = recorded.then(|| super::session_bodies(&session, &path, false, false).map(|(b, _)| b)).transpose();
            Ok((made, bodies.map_err(|e| rebuilds(e.to_string()))?))
        })
        .and_then(|(made, bodies)| Ok((made, bodies, aside_bodies(&session, &path, &facts[at]).map_err(rebuilds)?)));
    match made {
        Ok(((content, encoded), bodies, aside)) => {
            Ok(Save { digest: super::digest_kept(&encoded.bytes), file: path, session, container, encoded, content, bodies, aside })
        }
        Err(not) => {
            // A prepared design goes back, to start again from.
            if facts[at].prepared.is_some() {
                nodes[at].prepared = Some(session);
            }
            Err(not)
        }
    }
}

/// `s` (`who`) takes in each written file of `written` (by its node: the link's component, its file, its bodies as saved, the digest
/// and design of its bytes), one after another, each compared with `s` just before it ([`taken_only`]): the first that changes
/// anything else is not written, and why. A taking that fails is `s`'s own failure (`None` for this design).
type Written = (usize, (u64, PathBuf, super::Linked, String, Arc<Document>));

fn take_in(s: &mut Session, written: Vec<Written>, who: &str) -> std::result::Result<(), (usize, Reason)> {
    // Compared as saved: the design with what the session keeps beside it (hidden items, the last good dimension values).
    let saved = |s: &Session| match crate::as_saved(&s.doc, &s.visibility, &s.dimension_values) {
        std::borrow::Cow::Borrowed(_) => s.doc.clone(),
        std::borrow::Cow::Owned(doc) => Arc::new(doc),
    };
    for (child, taken) in written {
        let (before, comp) = (saved(s), taken.0);
        hold_as_written(s, vec![taken]).map_err(|e| (child, (WriteReason::DoesNotRebuild, std::format!("{who} can't take it in: {e}"))))?;
        if let Some(what) = taken_only(&before, &saved(s), comp) {
            let said = std::format!(
                "{who} can't hold it as it is saved: taking in its new bodies would change {what} in {who}; Update Links there takes such a change in"
            );
            return Err((child, (WriteReason::KeptBodies, said)));
        }
    }
    Ok(())
}

/// This design takes in, on a copy, each saved file it records, compared as a file's owner is ([`take_in`]); the first it can't hold
/// as saved is not written, and why. Its own taking happens when they are saved ([`walk`]), from the same design.
fn held_here(s: &Session, facts: &[FileFacts], order: &[usize], saves: &BTreeMap<usize, Save>) -> Option<(usize, Reason)> {
    let mut here = s.scratch();
    let written: Vec<Written> = order
        .iter()
        .rev()
        .filter_map(|at| Some((*at, saves.get(at)?)))
        .flat_map(|(at, save)| {
            let mine = facts[at].placements.iter().filter(|p| p.owner.is_none() && p.records);
            mine.filter_map(move |p| {
                let bodies = match save.aside.get(&(None, p.component)) {
                    Some(aside) => aside.as_ref()?,
                    None => save.bodies.as_ref()?,
                };
                Some((at, (p.component, PathBuf::from(&save.file), copy(bodies), save.digest.clone(), save.session.doc.clone())))
            })
        })
        .collect();
    take_in(&mut here, written, "this design").err()
}

/// What differs in `after`, the design `before` once its link of component `comp` took in its file, besides what may, each found by
/// what the document itself says, never by a name: the geometry of the link's Import feature ([`links_import`], [`put_back_geometry`]:
/// its STEP text and records; not its body or face names, nor any other field of it); a Mesh Import that did not exist; the link's
/// record of its file. Compared by the document's own equality, with those put back as they were. A Mesh Import that existed may differ
/// in nothing. `None`: nothing.
fn taken_only(before: &Document, after: &Document, comp: u64) -> Option<String> {
    let link = before.links.get(&comp)?;
    let mut probe = after.clone();
    if let Some(taken) = probe.links.get_mut(&comp) {
        (taken.file_sha256, taken.parameter_source_values, taken.parameter_source_sha256) =
            (link.file_sha256.clone(), link.parameter_source_values.clone(), link.parameter_source_sha256.clone());
    }
    if let Some(id) = links_import(before, comp, link) {
        put_back_geometry(before, &mut probe, id);
    }
    let added = |f: &solidcraft_doc::Feature| before.feature(f.id).is_none() && matches!(f.kind, FeatureKind::MeshImport { .. });
    if probe.features.iter().any(added) {
        probe.features.retain(|f| !added(f));
        (probe.next_id, probe.marker) = (before.next_id, before.marker);
    }
    (probe != *before).then(|| first_difference(before, &probe))
}

/// What the bytes saved at `path`, read back as a design (no model, no rebuild, no bodies read back), hold otherwise than `compared`,
/// the design they were made from, as saved ([`crate::as_saved`]): the bytes are that design. Only what a save without linked bodies
/// sets may differ, each found by what the document says (`leave_out_linked_bodies`): the geometry of the Import of each link with no
/// importer that may leave its bodies out ([`leaves_out`]), emptied, and the document's `linked_bodies_left_out`. `None`: nothing.
fn read_back(path: &str, bytes: &[u8], compared: &Document) -> Option<String> {
    let mut doc = match super::read_document(Path::new(path), bytes, false) {
        Ok((doc, _)) => doc,
        Err(e) => return Some(e.to_string()),
    };
    super::resolve_design_links(&mut doc, Some(path));
    let lean = std::mem::replace(&mut doc.linked_bodies_left_out, compared.linked_bodies_left_out);
    for (comp, link) in compared.links.iter().filter(|(_, l)| l.importer.is_none()) {
        if let Some(id) = leaves_out(compared, *comp, link, path) {
            put_back_geometry(compared, &mut doc, id);
        }
    }
    let what = (doc != *compared).then(|| first_difference(compared, &doc))?;
    Some(match lean {
        true => std::format!("its save without linked bodies would leave out {what}"),
        false => std::format!("its saved bytes would hold {what} otherwise"),
    })
}

/// The Import feature the link of component `comp` names, when the document says it is that link's: an Import feature in the link's own
/// component, which no other link names (a feature two links name is nobody's). The one answer both comparisons use ([`taken_only`],
/// [`read_back`]).
fn links_import(doc: &Document, comp: u64, link: &DesignLink) -> Option<u64> {
    let named_once = |id: u64| doc.links.values().filter(|l| l.feature == id).count() == 1;
    doc.feature(link.feature).filter(|f| f.component == comp && matches!(f.kind, FeatureKind::Import { .. }) && named_once(f.id)).map(|f| f.id)
}

/// The link's Import ([`links_import`]) when a save without linked bodies at `path` may leave its bodies out: the link passes the
/// encoder's own check that its file gives them back when the design is opened (`link_file_problem`, as `leave_out_linked_bodies`
/// asks it).
fn leaves_out(doc: &Document, comp: u64, link: &DesignLink, path: &str) -> Option<u64> {
    links_import(doc, comp, link).filter(|_| super::link_file_problem(doc, comp, link, Some(path)).is_none())
}

/// The geometry of the Import feature `id` in `now` put back as `was` holds it: its STEP text and its records, the fields a taking sets
/// (`take_bodies`, from the design's bodies) and a save without linked bodies empties (`leave_out_linked_bodies`). Every other field of
/// it stays as `now` has it, to be compared.
fn put_back_geometry(was: &Document, now: &mut Document, id: u64) {
    let was = was.feature(id).map(|f| &f.kind);
    if let (Some(FeatureKind::Import { step, records, .. }), Some(FeatureKind::Import { step: now_step, records: now_records, .. })) =
        (was, now.feature_mut(id).map(|f| &mut f.kind))
    {
        (*now_step, *now_records) = (step.clone(), records.clone());
    }
}

/// The first thing `after` holds otherwise than `before`, in words a user knows.
fn first_difference(before: &Document, after: &Document) -> String {
    let feature = |id: u64| after.feature(id);
    let changed = before.features.iter().find(|f| feature(f.id).is_none_or(|now| now != *f));
    match changed.map(|f| (f, feature(f.id))) {
        Some((f, None)) => std::format!("its feature {}, which would be removed", f.name),
        Some((f, Some(now))) if now.body_names != f.body_names => std::format!("the names of the bodies of {}", f.name),
        Some((f, Some(now))) if now.link_faces != f.link_faces => std::format!("the names of the faces of {}", f.name),
        Some((f, Some(_))) if matches!(f.kind, FeatureKind::MeshImport { .. }) => std::format!("a mesh ({})", f.name),
        Some((f, Some(now))) if now.kind != f.kind => std::format!("the bodies of {}", f.name),
        Some((f, Some(_))) => std::format!("its feature {}", f.name),
        None if before.features.len() != after.features.len() => "its features".to_owned(),
        None if before.materials != after.materials || before.user_materials != after.user_materials => "a material".to_owned(),
        None if before.appearances != after.appearances => "a look".to_owned(),
        None if before.configs != after.configs => "a rule or a configuration column".to_owned(),
        None if before.timeline_groups != after.timeline_groups => "a timeline group".to_owned(),
        None if before.links != after.links => "a link".to_owned(),
        None => "something else of its own".to_owned(),
    }
}

/// The bodies of the file `session` holds as it is saved, for each placement of `f` aside of the chosen side, built as its link builds
/// it: the design as saved, the values it asks set within the limits the part declares, with its rules (`set_parameters_within_limits`),
/// rebuilt on a copy, each set of values once. A design whose own links would then pass other values is not built here: its links would
/// read the files below as they are, not as this write leaves them. Such a placement of this design takes nothing in (`None`), and its
/// file reads as changed until Update Links builds it; one held by a file can't be left so, as its file would be saved with a record of
/// bytes no longer on disk. Why not, naming the placement.
fn aside_bodies(session: &Session, path: &str, f: &FileFacts) -> std::result::Result<BTreeMap<(Option<String>, u64), Option<super::Linked>>, String> {
    let mut built: BTreeMap<&BTreeMap<String, String>, Option<super::Linked>> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for (p, _) in f.placements.iter().zip(aside(f, &sides(f))).filter(|(_, aside)| *aside) {
        let fails = |why: String| format!("{} can't build it with the values it asks: {why}", who(p));
        let mut doc = (*session.doc).clone();
        doc.set_parameters_within_limits(&p.builds_with.clone().into_iter().collect::<Vec<_>>()).map_err(|e| fails(e.to_string()))?;
        let drives = doc.links.values().any(|l| l.is_design() && link_facts_in(&doc, l, FileSeen::Current).passes_other_values != Ok(false));
        if drives && p.owner.is_some() {
            return Err(fails("it would pass other values to the designs it links, which this write does not prepare".into()));
        }
        if drives {
            out.insert((None, p.component), None);
            continue;
        }
        if !built.contains_key(&p.builds_with) {
            let mut part = session.scratch();
            part.share_doc(Arc::new(doc));
            part.refresh();
            if let Some(why) = failing(&part) {
                return Err(fails(why));
            }
            built.insert(&p.builds_with, Some(super::session_bodies(&part, path, false, false).map_err(|e| fails(e.to_string()))?.0));
        }
        if let Some(Some(bodies)) = built.get(&p.builds_with) {
            out.insert((p.owner.clone(), p.component), Some(copy(bodies)));
        }
    }
    Ok(out)
}

/// Another of `linked`, which each link that takes it holds on its own.
fn copy(linked: &super::Linked) -> super::Linked {
    let (name, step, faces, metadata, properties, meshes, notes) = linked;
    let step = solidcraft_io::StepFeature {
        name: step.name.clone(),
        kind: step.kind.clone(),
        body_names: step.body_names.clone(),
        invisible: step.invisible.clone(),
        warnings: step.warnings.clone(),
        import: step.import.clone(),
    };
    (name.clone(), step, faces.clone(), metadata.clone(), properties.clone(), meshes.clone(), notes.clone())
}

/// Why the file in `bytes` does not build opened as opening it would, rebuilt from its features rather than the model of the copy kept open.
fn unbuilt(path: &str, bytes: &[u8], validation: solidcraft_kernel::Validation) -> Option<String> {
    let built = file::opened_from_bytes(path, bytes, None, validation, false).and_then(|(s, _)| super::session_bodies(&s, path, false, false));
    built.err().map(|e| format!("opened fresh from the bytes it would be written with, it does not build: {e}"))
}

/// The digest of the design in the bytes a file is saved with: a container's document and every part a signature covers, not its caches,
/// whose model cache records how long each feature took to rebuild, so its bytes are never the same twice.
fn content(bytes: &[u8], container: bool) -> solidcraft_io::Result<String> {
    if !container {
        return Ok(DesignLink::file_digest(bytes));
    }
    solidcraft_io::design_content_sha256(bytes)
}

/// Carry out `plan` in the design it was worked out from, when that and the tabs are as they were and `preview` is its token: save each
/// `ready` file, in path order, and record in this design what each saved file holds. Otherwise nothing is written and the plan comes back.
/// `None`: cancelled before the first save.
fn publish(s: &mut Session, plan: Plan, preview: &str, given: &[TabSnapshot]) -> Result<Option<std::result::Result<Vec<WriteFileRow>, Plan>>> {
    if s.open_designs.copy {
        return Err(bad(CMD, "values are written from the open design, not from a copy of it"));
    }
    cancel_before(0);
    if solidcraft_doc::progress::cancelled() {
        return Ok(None);
    }
    if plan.token != preview || !plan.fits(s, given) {
        return Ok(Some(Err(plan)));
    }
    let edits = plan.edits;
    Ok(Some(Ok(without_drive(s, |s| walk(s, plan.files, edits)))))
}

/// Save each `ready` file, every file before the files that record it, then put in this design, for each of its placements of a saved
/// file, that file's bodies as it is saved and the record of its bytes. Cancel is asked for before each file after the first; a save
/// already begun asks for itself. A file that is not saved stops the files that record it ([`stop_recorders`]); a file not saved that
/// records one that was says so. A `ready` tab's design, prepared at its values, is handed to the caller to adopt in its tab
/// ([`Session::take_link_value_edits`]): it is not saved. The rows keep their order.
fn walk(s: &mut Session, files: Vec<(WriteFileRow, Option<Save>)>, mut edits: BTreeMap<String, TabEdit>) -> Vec<WriteFileRow> {
    let cancelled = solidcraft_doc::progress::cancelled;
    let (mut rows, mut saves): (Vec<WriteFileRow>, Vec<Option<Save>>) = files.into_iter().unzip();
    let (mut begun, mut held) = (false, Vec::new());
    for at in children_first(&rows) {
        if rows[at].state != WriteState::Ready {
            continue;
        }
        if rows[at].tab {
            let Some(edit) = edits.remove(&rows[at].path) else {
                (rows[at].state, rows[at].detail) = (WriteState::Failed, Some("its prepared design was not kept for its tab".to_owned()));
                continue;
            };
            cancel_before(at + 1);
            if std::mem::replace(&mut begun, true) && cancelled() {
                rows[at].state = WriteState::Cancelled;
            } else {
                s.link_value_edits.push(edit);
                rows[at].state = WriteState::ChangedInTab;
            }
            continue;
        }
        let Some(mut save) = saves[at].take() else { continue };
        cancel_before(at + 1);
        let stopped = std::mem::replace(&mut begun, true) && cancelled();
        let kept = || backup_kept(&solidcraft_io::backup_path(Path::new(&save.file))).map(EngineError::Other);
        let saved = (!stopped).then(|| match failed_save(&save.file).or_else(kept) {
            Some(e) => Err(e),
            None => file::save_prepared(&mut save.session, &save.file, save.container, save.encoded),
        });
        match saved {
            Some(Ok(_)) => {
                let row = &mut rows[at];
                for p in row.placements.iter().filter(|p| p.held_in.is_none()) {
                    let bodies = match save.aside.get(&(None, p.component)) {
                        Some(Some(bodies)) => Some(bodies),
                        // It keeps what it has: its file reads as changed until Update Links builds it at its own values.
                        Some(None) => continue,
                        None => save.bodies.as_ref(),
                    };
                    match bodies {
                        Some(bodies) => {
                            held.push((p.component, PathBuf::from(&save.file), copy(bodies), save.digest.clone(), save.session.doc.clone()))
                        }
                        None => {
                            if let Some(link) = s.doc_mut().links.get_mut(&p.component) {
                                link.record_read(save.digest.clone(), Some(&save.session.doc));
                            }
                        }
                    }
                }
                row.state = WriteState::Saved;
                row.backup = Some(solidcraft_io::backup_path(Path::new(&save.file)).display().to_string());
            }
            Some(Err(e)) if !cancelled() => {
                (rows[at].state, rows[at].detail) = (WriteState::Failed, Some(e.to_string()));
                stop_recorders(&mut rows, at, format!("its save failed: {e}"));
            }
            _ => {
                rows[at].state = WriteState::Cancelled;
                stop_recorders(&mut rows, at, "Cancel came before it".to_owned());
            }
        }
    }
    if let Err(e) = hold_as_written(s, held) {
        log::warn!("{CMD}: the files were written, but this design could not take them in: {e}");
    }
    let saved: BTreeSet<String> = rows.iter().filter(|r| r.state == WriteState::Saved).map(|r| r.path.clone()).collect();
    for row in rows.iter_mut().filter(|r| r.state != WriteState::Saved) {
        let name = file_name(&row.path);
        for child in row.records.iter().filter(|c| saved.contains(*c)) {
            let said = format!("`{}` was saved before this stopped; Update Links in `{name}` takes it in", file_name(child));
            row.detail = Some(row.detail.take().map_or_else(|| said.clone(), |was| format!("{was}. {said}")));
        }
    }
    rows
}

/// The rows' places, each after every file it records, otherwise in the rows' order.
fn children_first(rows: &[WriteFileRow]) -> Vec<usize> {
    let mut done = vec![false; rows.len()];
    let mut order = Vec::with_capacity(rows.len());
    let waits = |i: usize, done: &[bool]| rows[i].records.iter().any(|c| rows.iter().zip(done).any(|(r, d)| &r.path == c && !d));
    while let Some(i) = (0..rows.len()).find(|&i| !done[i] && !waits(i, &done)).or_else(|| (0..rows.len()).find(|&i| !done[i])) {
        done[i] = true;
        order.push(i);
    }
    order
}

/// The file of row `at` is not saved (`what` happened to it): every file still to be saved that records it, through every level, is not
/// saved in this call either, since it would hold a record of bytes that are not on disk. A file that does not record it is saved as
/// planned.
fn stop_recorders(rows: &mut [WriteFileRow], at: usize, what: String) {
    let (path, child) = (rows[at].path.clone(), file_name(&rows[at].path));
    for i in 0..rows.len() {
        if rows[i].state == WriteState::Ready && rows[i].records.contains(&path) {
            let said = format!("`{child}` was not written: {what}");
            (rows[i].state, rows[i].reason, rows[i].detail) = (WriteState::LeftOut, Some(WriteReason::ChildNotWritten), Some(said.clone()));
            stop_recorders(rows, i, said);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: this build's storage keeps no backup, as the browser's.
    pub(super) static BROWSER_STORAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: each file prepared comes out other than the preview's, as when its rebuild used a font that appeared since.
    pub(super) static ALTER_PREPARED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: preparing a file panics.
    pub(super) static PANIC_PREPARING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: Cancel comes, through the watched work's own progress, at this place: 0 as publishing starts, then as the walk
    /// reaches each row (`MAX`: once all is prepared).
    pub(super) static CANCEL_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Tests: the design whose path ends so refuses the name that ends so, as a server allowed from one design and not another.
    pub(super) static REFUSE: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
    /// Tests: the save of the file of this name fails.
    pub(super) static FAIL_SAVE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// Tests: the lookup of a backup's directory entry fails.
    pub(super) static FAIL_LOOKUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: how many times a listing has worked out a file's digests.
    pub(super) static DIGESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tests: how many times a listing has built a design's index of who reads each name.
    pub(super) static INDEXES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tests: the steps one listing took, before its walk and in all.
    pub(super) static SPENT: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// Tests: the most bytes one listing keeps.
    pub(super) static LISTED_BYTES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Tests: Cancel comes as the disk is asked for the file of this number; the files asked for.
    pub(super) static ASKED: std::cell::RefCell<(Option<usize>, Vec<PathBuf>)> = const { std::cell::RefCell::new((None, Vec::new())) };
}

fn cancel_before(place: usize) {
    let _ = place;
    #[cfg(test)]
    if CANCEL_AT.with(std::cell::Cell::get) == Some(place)
        && let Some(progress) = solidcraft_doc::progress::current()
    {
        progress.cancel();
    }
}

/// Tests: the save of `file` fails.
fn failed_save(file: &str) -> Option<EngineError> {
    let _ = file;
    #[cfg(test)]
    if FAIL_SAVE.with(|f| f.borrow().as_deref() == Path::new(file).file_name().and_then(|n| n.to_str())) {
        return Some(EngineError::Other("a test's save that fails".into()));
    }
    None
}

/// Tests: the disk is asked for `file`, by a prepare.
fn asked_of(file: &Path) {
    let _ = file;
    #[cfg(test)]
    ASKED.with(|a| {
        let (cancel_at, asked) = &mut *a.borrow_mut();
        asked.push(file.to_path_buf());
        if *cancel_at == Some(asked.len())
            && let Some(progress) = solidcraft_doc::progress::current()
        {
            progress.cancel();
        }
    });
}

fn browser_storage() -> bool {
    #[cfg(test)]
    if BROWSER_STORAGE.with(std::cell::Cell::get) {
        return true;
    }
    cfg!(target_arch = "wasm32")
}

fn refuse_browser() -> Result<()> {
    match browser_storage() {
        true => Err(bad(CMD, "this storage keeps no backup of a file it replaces, so values are not written into linked designs here")),
        false => Ok(()),
    }
}

fn answer(preview: Option<String>, committed: bool, files: Vec<WriteFileRow>, reason: Option<&str>) -> Result<Value> {
    super::reply(CMD, WriteLinkValuesResult { preview, committed, files, reason: reason.map(str::to_owned), param_warnings: Vec::new() })
}

fn cancelled() -> Result<Value> {
    answer(None, false, Vec::new(), Some("cancelled before anything was written"))
}

impl Session {
    /// The reply of a dry run of `component.write_link_values` with the parameters `p`, as `caller` would get it, which changes nothing
    /// here, and its plan to offer to the write; none when it was cancelled.
    /// `tabs`: the designs open in other tabs, which it reads there and would write there; a design open in a tab not given is left out.
    pub fn preview_link_values(&self, caller: &Caller, p: &Value, tabs: &[TabSnapshot]) -> Result<(Value, Option<Plan>)> {
        caller.run(|| self.preview_here(p, tabs))
    }

    fn preview_here(&self, p: &Value, tabs: &[TabSnapshot]) -> Result<(Value, Option<Plan>)> {
        let spec = crate::find_command(CMD).ok_or_else(|| EngineError::UnknownCommand(CMD.into()))?;
        let mut p = p.as_object().cloned().unwrap_or_default();
        p.insert("dry_run".into(), true.into());
        let p = Value::Object(p);
        self.check_command(spec, &p)?;
        let mut plan = None;
        let dry_run = || {
            refuse_browser()?;
            plan = prepare_plan(self, &Request::read(self, &p, false)?, tabs)?;
            plan.as_ref().map_or_else(cancelled, |plan| answer(Some(plan.token.clone()), false, plan.rows(), None))
        };
        let scope = crate::crash::Scope::enter();
        let checked = || crate::schema::run_read_query_checked(self.param_check, &p, CMD, dry_run);
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(checked));
        drop(scope);
        let reply = reply.map_err(|p| EngineError::Internal(CMD.into(), crate::panic_words(&*p)))??;
        Ok((reply, plan))
    }

    /// Let the next write of the preview `plan` was made for ([`Session::preview_link_values`]) use it, with the designs open in other
    /// tabs as they are now (`tabs`), which it writes there: only the next write gets them.
    pub fn offer_link_values(&mut self, plan: Option<Plan>, tabs: Vec<TabSnapshot>) {
        self.offered_link_values = plan.map(Box::new);
        self.offered_link_value_tabs = tabs;
    }

    /// The tabs' designs the last write set values in, each for its tab to adopt ([`adopt_link_values`]).
    pub fn take_link_value_edits(&mut self) -> Vec<TabEdit> {
        std::mem::take(&mut self.link_value_edits)
    }

    /// Whether a plan is offered.
    pub fn link_values_offered(&self) -> bool {
        self.offered_link_values.is_some()
    }

    /// Nothing is offered any more.
    pub fn withdraw_link_values(&mut self) {
        self.offered_link_values = None;
        self.offered_link_value_tabs = Vec::new();
    }
}

/// `component.write_link_values`.
pub(super) fn write_values(s: &mut Session, p: &Value) -> Result<Value> {
    let offered = s.offered_link_values.take();
    let given = std::mem::take(&mut s.offered_link_value_tabs);
    s.link_value_edits.clear();
    refuse_browser()?;
    let dry_run = p.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let preview = p.get("preview").and_then(Value::as_str);
    if !dry_run && preview.is_none() {
        return Err(bad(CMD, "pass `dry_run: true` for a preview, or `preview`: the token a preview returned, to write it"));
    }
    let request = Request::read(s, p, !dry_run)?;
    let usable = |plan: &Plan| {
        !dry_run
            && preview == Some(plan.token.as_str())
            && plan.request == request.given
            && plan.choices == request.choices
            && plan.is_current(s, &given)
    };
    let offered = offered.filter(|plan| usable(plan)).map(|plan| *plan);
    // A tab's edit is made from the tab as it is now: an offered plan's tabs are prepared again, and one that comes out otherwise sends the
    // write back to prepare everything again.
    let offered = offered.and_then(|mut plan| fresh_tabs(s, &mut plan, &given).then_some(plan));
    let plan = match offered {
        Some(plan) => Some(plan),
        None => prepare_plan(s, &request, &given)?,
    };
    let Some(mut plan) = plan else { return cancelled() };
    let mut reason = None;
    if let Some(preview) = preview.filter(|_| !dry_run) {
        let token = plan.token.clone();
        plan = match publish(s, plan, preview, &given)? {
            None => return cancelled(),
            Some(Ok(rows)) => return answer(Some(token), true, rows, None),
            Some(Err(plan)) if plan.fits(s, &given) => plan,
            Some(Err(_)) => match prepare_plan(s, &request, &given)? {
                Some(plan) => plan,
                None => return cancelled(),
            },
        };
        reason = Some("this design or a file changed since the preview: nothing was written, and this is the new preview");
    }
    answer(Some(plan.token.clone()), false, plan.rows(), reason)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "component_write_values_tests.rs"]
mod tests;
