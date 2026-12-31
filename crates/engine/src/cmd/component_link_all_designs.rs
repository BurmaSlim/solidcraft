//! Every parameter in the tree of design files this design links (`parameters.all_designs`), once per placement, read from the files
//! and never built: where each is defined, where it is passed by name, and where a design keeps its own value instead.
//!
//! The files are read by Write Values' walk ([`read_all`]) in its listing mode: each once by its real path, a name a link refuses never
//! read. A placement is a chain of linked components from this design. Its values are worked out as the drive works them out
//! ([`link_values`]), on the design as read, with its configuration row and then the values its link gives it, within its limits, and
//! nothing is built. So a value that only a build gives (one that reads a dimension a sketch measures, in a linked design) is never
//! shown, and nor is anything worked out from it, below as well. Each step is charged to one budget before it is taken.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use solidcraft_doc::expr::{self, Kind};
use solidcraft_doc::{DesignLink, Document, FeatureKind, ReferenceIndex};

use super::super::parameters::{Host, MAX_DEPTH, Names, Took, drives, link_values, matches_newly, plain_values, text_at, values_changed};
use super::{Edge, FileFacts, Given, Node, file_name, going, opened_file, read_all};
use crate::params::bad;
use crate::schema::parameters_all_designs::{AllDesignsResult, KeptOwn, ParameterRow, Placement, SetBy, State, UsedBy};
use crate::{EngineError, Result, Session};

const CMD: &str = "parameters.all_designs";
const MAX_PLACEMENTS: usize = 10_000;
const MAX_ROWS: usize = 10_000;
/// Placements a row is passed to or kept in, and designs it is used in, over every row.
const MAX_ENTRIES: usize = 200_000;
/// Bytes of the names, expressions and words of the reply.
const MAX_TEXT: usize = 32 << 20;
/// Steps of work: bytes of a design copied (as it expands, only by a placement given values), parameters evaluated or matched, parameters
/// and feature fields reached.
const BUDGET: u64 = 100_000_000;

const MEASURED: &str = "it reads a dimension a sketch measures, which only building the design gives here";
const WORK: &str = "the designs take more work to list than one listing does";
const MORE: &str = "the designs hold more than one listing gives: list a component or filter the names";

/// What one listing may still do and keep, from before its first file is read to its reply: steps of work, bytes of text, and why it was
/// cut off. Discovery charges it, then the walk takes it over.
pub(super) struct Ledger {
    work: u64,
    text: usize,
    cut: Option<String>,
}

impl Ledger {
    fn new() -> Ledger {
        Ledger { work: BUDGET, text: 0, cut: None }
    }
}

/// The steps left (`None`: not a listing, which has no limit).
pub(super) fn left(ledger: &Option<&mut Ledger>) -> u64 {
    ledger.as_deref().map_or(u64::MAX, |l| if l.cut.is_some() { 0 } else { l.work })
}

/// `steps` given back that were taken for work not done.
pub(super) fn give(ledger: &mut Option<&mut Ledger>, steps: u64) {
    if let Some(l) = ledger.as_deref_mut() {
        l.work = l.work.saturating_add(steps);
    }
}

/// Whether the listing has stopped.
pub(super) fn spent(ledger: &Option<&mut Ledger>) -> bool {
    ledger.as_deref().is_some_and(|l| l.cut.is_some())
}

/// Whether `steps` more steps are left and `bytes` more of text fit, taking them; once either does not, nothing more is (`None`: not a
/// listing, which has no limit).
pub(super) fn take(ledger: &mut Option<&mut Ledger>, steps: u64, bytes: usize) -> bool {
    let Some(l) = ledger.as_deref_mut() else { return true };
    if l.cut.is_some() {
        return false;
    }
    match l.work.checked_sub(steps) {
        Some(left) => l.work = left,
        None => {
            l.cut = Some(WORK.to_owned());
            return false;
        }
    }
    l.text = l.text.saturating_add(bytes);
    if l.text > MAX_TEXT {
        l.cut = Some(MORE.to_owned());
        return false;
    }
    true
}

/// What is known at a placement read and worked out: what its children are worked out from.
struct Frame<'a> {
    at: usize,
    /// Its file (0: this design).
    file: usize,
    doc: &'a Document,
    host: Host,
    /// Names whose values only a build gives.
    uncertain: BTreeSet<String>,
    /// The row of each of its parameters.
    groups: BTreeMap<&'a str, usize>,
    changed: bool,
    depth: u32,
    /// The files above it, its own included.
    files: Vec<usize>,
    /// Why its links are not followed.
    stop: Option<&'static str>,
    /// Whether its links have the bodies its file was saved with, so that their records say what the model shows below it: the drive
    /// follows the links inside a design only when its own link drives it, not when it passes only plain values or a configuration.
    as_saved: bool,
}

/// A placement's values, worked out from its link.
struct Worked {
    host: Host,
    took: BTreeMap<String, Took>,
    plain: BTreeMap<String, String>,
    /// Names a rule of its design drives, whatever it is given.
    by_rule: BTreeSet<String>,
    uncertain: BTreeSet<String>,
    /// The text its host and names keep, until the placements below it are listed.
    held: u64,
}

struct Walk<'a> {
    s: &'a Session,
    nodes: &'a [Node],
    facts: &'a [FileFacts],
    /// Each design's links to design files (`None`: this design), one per component.
    children: BTreeMap<Option<usize>, Vec<&'a Edge>>,
    /// Each file's placements below it in order (0: this design), with their components' names: sorted once per file.
    kids: BTreeMap<usize, Vec<(&'a str, u64, Option<&'a Edge>)>>,
    places: Vec<Placement>,
    rows: Vec<ParameterRow>,
    /// Each file's index of who reads each name (0: this design), built once, as read.
    index: BTreeMap<usize, ReferenceIndex>,
    /// Each file's digests, by whether an importer reads it: worked out once, which reads all a container's parts, within what the listing
    /// keeps of its files.
    digests: BTreeMap<(usize, bool), super::super::FileDigests>,
    /// What the calls on each file cost (0: this design).
    costs: BTreeMap<usize, Costs>,
    /// Each file's parameters by name, for the drive's lookups (0: this design).
    names: BTreeMap<usize, Names>,
    /// Each file's parameters evaluated as it was read, for the placements that change nothing in it, with the bytes it keeps.
    hosts: BTreeMap<usize, (u64, Host)>,
    /// What the filters take of each entry of the reply: a look, and the filter's text matched in a row's name.
    per_entry: u64,
    work: u64,
    entries: usize,
    text: usize,
    cut: Option<String>,
}

pub(in crate::cmd) fn all_designs(s: &mut Session, p: &Value) -> Result<Value> {
    // One budget for the whole listing, from here to the reply: finding the component among the components' names, by its text, and this
    // design's file are its first steps. Its file's name as the reply writes it, the four copies of it read uses, and the filter's
    // lowercase copy, are kept to the end.
    let mut ledger = Ledger::new();
    let names: usize = s.doc.components.iter().map(|c| 1 + c.name.len()).sum();
    let asked = p.get("component").map_or(0, |c| c.as_str().map_or(16, str::len));
    let root = s.path.as_ref().or(s.source_path.as_ref());
    let first = (1 + names + asked + root.map_or(0, String::len)) as u64;
    let lower = 3 * p.get("filter").and_then(Value::as_str).map_or(0, str::len);
    let fits = take(&mut Some(&mut ledger), first, root.map_or(0, |r| sized(&[r]) + 4 * r.len()).saturating_add(lower));
    let component = match p.get("component") {
        None | Some(Value::Null) => None,
        Some(_) if !fits => None,
        Some(_) => {
            let comp = super::super::component_key(s, p, "component", CMD)?;
            s.doc.links.contains_key(&comp).then_some(comp).map(Some).ok_or_else(|| bad(CMD, "that component links no design file"))?
        }
    };
    // A copy of the design answering this keeps its file as `source_path`: its links resolve from there.
    let path = root.filter(|_| fits).cloned();
    let own = path.as_deref().and_then(opened_file);
    let (open, by_file) = (own.iter().cloned().collect(), BTreeMap::new());
    let given = Given { open: &open, tabs: &[], by_file: &by_file, listing: true };
    let (nodes, facts, edges, _) = read_all(&s.doc, path.as_deref(), &given, own.as_ref(), Some(&mut ledger));
    let mut children: BTreeMap<Option<usize>, Vec<&Edge>> = BTreeMap::new();
    // A file read twice through its names gives its links twice. Grouping them is a step each, and the files' names are in the reply.
    let named = take(&mut Some(&mut ledger), (edges.len() + facts.len()) as u64, facts.iter().map(|f| sized(&[&f.path])).sum::<usize>());
    let mut seen = BTreeSet::new();
    for e in edges.iter().filter(|e| seen.insert((e.owner, e.component))) {
        children.entry(e.owner).or_default().push(e);
    }
    let mut walk = Walk {
        s,
        nodes: &nodes,
        facts: &facts,
        children,
        kids: BTreeMap::new(),
        places: Vec::new(),
        rows: Vec::new(),
        index: BTreeMap::new(),
        digests: BTreeMap::new(),
        costs: BTreeMap::new(),
        names: BTreeMap::new(),
        hosts: BTreeMap::new(),
        per_entry: 1 + p.get("filter").and_then(Value::as_str).map_or(0, |f| 2 * f.len() as u64),
        work: ledger.work,
        entries: 0,
        text: ledger.text,
        cut: ledger.cut,
    };
    #[cfg(test)]
    let before = BUDGET - walk.work;
    walk.run();
    if edges.len() >= super::MAX_LISTED_LINKS {
        walk.stop(MORE);
    }
    walk.used_by();
    #[cfg(test)]
    super::SPENT.with(|n| n.set((before, BUDGET - walk.work)));
    if solidcraft_doc::progress::cancelled() {
        return Err(EngineError::Cancelled(CMD.into()));
    }
    let files = std::iter::once(path).chain(facts.iter().map(|f| named.then(|| f.path.clone()))).collect();
    let (places, mut rows, why) = (walk.places, walk.rows, walk.cut);
    // Only the rows asked for; every placement stays, for the rows to name. The filter's text is charged with each row accepted.
    let filter = p.get("filter").and_then(Value::as_str).filter(|f| !f.is_empty() && !rows.is_empty()).map(str::to_lowercase);
    let passed_only = p.get("passed_only").and_then(Value::as_bool).unwrap_or(false);
    let mut under = vec![component.is_none(); places.len()];
    for (i, place) in places.iter().enumerate() {
        under[i] |= place.parent.is_some_and(|parent| under[parent] || (parent == 0 && place.component == component));
    }
    rows.retain(|r| {
        let named = filter.as_ref().is_none_or(|f| r.name.as_ref().is_none_or(|n| n.to_lowercase().contains(f)));
        let passed = !passed_only || r.name.is_none() || !r.passed_to.is_empty() || r.set_by.is_some();
        named && passed && (under[r.defined_in] || r.passed_to.iter().any(|&p| under[p]))
    });
    super::super::reply(CMD, AllDesignsResult { files, placements: places, rows, truncated: why.is_some(), why })
}

impl<'a> Walk<'a> {
    /// Whether `steps` of work are left, taking them; once they are not, nothing more is listed.
    fn spend(&mut self, steps: u64) -> bool {
        match self.work.checked_sub(steps) {
            Some(left) if self.cut.is_none() => {
                self.work = left;
                true
            }
            _ => {
                self.stop(WORK);
                false
            }
        }
    }

    fn stop(&mut self, why: &str) {
        self.cut.get_or_insert_with(|| why.to_owned());
    }

    /// Whether `steps` of work are left and `bytes` more kept until the reply fit, taking them: what a design's index, names and
    /// evaluation keep counts as text does.
    fn keep(&mut self, steps: u64, bytes: u64) -> bool {
        self.text = self.text.saturating_add(usize::try_from(bytes).unwrap_or(usize::MAX));
        if self.text > MAX_TEXT {
            self.stop(MORE);
        }
        self.spend(steps)
    }

    /// Whether `doc`'s (the file `file`'s) parameters by name are kept, keeping them within the budget: each name copied once.
    fn named(&mut self, file: usize, doc: &Document) -> bool {
        if self.names.contains_key(&file) {
            return true;
        }
        let bytes: u64 =
            doc.params.iter().map(|p| 2 + (p.name.len() + p.unit.len()) as u64).chain(doc.text_params.iter().map(|t| 1 + t.name.len() as u64)).sum();
        if !self.keep(bytes, bytes) {
            return false;
        }
        self.names.insert(file, Names::of(doc));
        true
    }

    /// Whether a row's or a placement's `text` (as the reply writes it) and `entries` still fit, counting them, with the work they take
    /// later: their text read again for the reply and the filters, and each entry looked at by the filters.
    fn fits(&mut self, text: usize, entries: usize) -> bool {
        (self.text, self.entries) = (self.text.saturating_add(text), self.entries.saturating_add(entries));
        if self.text > MAX_TEXT || self.entries > MAX_ENTRIES || self.rows.len() >= MAX_ROWS || self.places.len() >= MAX_PLACEMENTS {
            self.stop(MORE);
        }
        let later = (2 * text as u64).saturating_add((entries as u64).saturating_mul(self.per_entry));
        self.cut.is_none() && self.spend(later) && going(&())
    }

    /// The costs of the calls the listing makes on `doc` (the file `file`, 0: this design), worked out once.
    fn costs(&mut self, file: usize, doc: &Document) -> Option<Costs> {
        if let Some(k) = self.costs.get(&file) {
            return Some(*k);
        }
        // Its lists' lengths, then its sketches' entries and its rules, each read once.
        if !self.spend(doc.reference_extent().saturating_add((doc.text_params.len() + doc.configs.rules.len()) as u64)) {
            return None;
        }
        // A linked design's rules are read and written out for their size, which its file's expanded bytes bound; this design's are
        // never evaluated here.
        let copy = file.checked_sub(1).and_then(|c| self.facts.get(c)).map(|f| f.expanded);
        if !self.spend(copy.unwrap_or(0)) {
            return None;
        }
        // Its size, its sketches' saved text included, each byte a step.
        let k = Costs::of(doc, copy);
        if !self.spend(k.n) {
            return None;
        }
        self.costs.insert(file, k);
        Some(k)
    }

    /// Whether the index of `doc` (the file `file`) is built, building it within the budget.
    fn indexed(&mut self, file: usize, doc: &Document) -> bool {
        if self.index.contains_key(&file) {
            return true;
        }
        // What it keeps: the names and references it reads, at most, and a place of 8 bytes for each reference, which takes 2 of them.
        let kept = self.costs.get(&file).map_or_else(|| doc.reference_steps(), |k| k.m);
        if !self.keep(0, kept.saturating_mul(5)) {
            return false;
        }
        #[cfg(test)]
        super::INDEXES.with(|n| n.set(n.get() + 1));
        match doc.reference_index(&mut self.work) {
            Some(index) => {
                self.index.insert(file, index);
                self.cut.is_none()
            }
            None => {
                self.stop(WORK);
                false
            }
        }
    }

    fn run(&mut self) {
        let s = self.s;
        // A placement is truncated until its rows are made: a listing cut off before then shows nothing of it as current.
        self.places.push(Placement { parent: None, component: None, name: None, file: Some(0), state: State::Truncated });
        // Its parameters evaluated, and its model's measured values read.
        let Some(k) = self.costs(0, &s.doc) else { return };
        if !self.spend(k.m.saturating_add(k.p).saturating_add(k.n)) || !self.keep(0, k.h) {
            return;
        }
        let host = Host::of(s);
        // This design passes the measured values it keeps: where the model measures another, at full precision, it is not known what the
        // model shows.
        let live = s.model.state().driven_params();
        let agree = |n: &str| match (live.get(n), host.values.get(n)) {
            (Some(now), Some(kept)) => now.close_to(kept),
            (None, None) => true,
            _ => false,
        };
        if !self.spend(k.meas) {
            return;
        }
        let seeds = measured(&s.doc).filter(|n| !agree(n)).map(str::to_owned).collect();
        let uncertain = self.closure(Some(0), &s.doc, seeds, 0);
        let mut frame = Frame {
            at: 0,
            file: 0,
            doc: &s.doc,
            host,
            uncertain,
            groups: BTreeMap::new(),
            changed: false,
            depth: 0,
            files: Vec::new(),
            stop: None,
            as_saved: true,
        };
        frame.groups = self.rows_at(&frame, None);
        self.finish(0, State::Current);
        self.below(&frame);
    }

    /// Each placement of `frame`'s design's links, in the order of their components' names.
    fn below(&mut self, frame: &Frame<'a>) {
        if !self.kids.contains_key(&frame.file) {
            let doc = frame.doc;
            let key = (frame.file != 0).then(|| frame.file - 1);
            // Its components by id, its links and edges, and their sort by name, which reads each name at most once for each of the
            // comparisons it is in.
            let edges_len = self.children.get(&key).map_or(0, Vec::len);
            let names_len: usize = doc.components.iter().map(|c| 1 + c.name.len()).sum();
            let k = (edges_len + doc.links.len()) as u64;
            let sort = (k.saturating_add(names_len as u64)).saturating_mul(1 + u64::from(k.max(1).ilog2()));
            if !self.spend(((doc.components.len() + doc.links.len() + edges_len) as u64).saturating_add(sort)) {
                return;
            }
            let edges = self.children.get(&key).map_or(&[][..], Vec::as_slice);
            let names: BTreeMap<u64, &'a str> = doc.components.iter().map(|c| (c.id, c.name.as_str())).collect();
            let name = |comp: u64| names.get(&comp).copied().unwrap_or("");
            let mut kids: Vec<_> = edges.iter().map(|e| (name(e.component), e.component, Some(*e))).collect();
            // A design link with no file: a design kept in its design, which this reads nothing of.
            kids.extend(doc.links.iter().filter(|(_, l)| l.is_design() && l.path.is_empty()).map(|(comp, _)| (name(*comp), *comp, None)));
            kids.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
            self.kids.insert(frame.file, kids);
        }
        for i in 0..self.kids.get(&frame.file).map_or(0, Vec::len) {
            if self.cut.is_some() || !going(&()) {
                return;
            }
            let Some(&(name, comp, edge)) = self.kids.get(&frame.file).and_then(|k| k.get(i)) else { return };
            self.visit(frame, comp, name, edge);
        }
    }

    fn visit(&mut self, up: &Frame<'a>, component: u64, name: &str, edge: Option<&'a Edge>) {
        let (nodes, facts) = (self.nodes, self.facts);
        // Its name, and the files above it searched and copied for its own.
        if !self.fits(sized(&[name]) + PLACE, 1) || !self.spend(2 * (u64::from(up.depth) + 1)) {
            return;
        }
        let at = self.places.len();
        let file = edge.and_then(|e| e.child);
        self.places.push(Placement {
            parent: Some(up.at),
            component: Some(component),
            name: Some(name.to_owned()),
            // A file not read names no file: past the limits, one stands for them all.
            file: file.filter(|&c| !facts[c].cut).map(|c| c + 1),
            state: State::Truncated,
        });
        let depth = up.depth + 1;
        let problem = match (edge, file) {
            _ if up.stop.is_some() => Some((State::Unreadable, up.stop.unwrap_or_default().to_owned())),
            (None, _) => Some((State::Unreadable, "a design kept in its design, with no file".to_owned())),
            (Some(_), None) => Some((State::Loop, "it links this design's own file".to_owned())),
            (Some(_), Some(c)) if up.files.contains(&c) => {
                Some((State::Loop, format!("its design `{}` is one above it, which it links back to", file_name(&facts[c].path))))
            }
            _ if depth > MAX_DEPTH => Some((
                State::TooDeep,
                format!("linked designs drive each other more than {MAX_DEPTH} deep: check that no design links one that links it back"),
            )),
            (Some(e), _) if e.refused.is_some() => Some((State::Unreadable, e.refused.as_deref().unwrap_or_default().to_owned())),
            (Some(_), Some(c)) if facts[c].cut => Some((State::Truncated, "not read: one listing reads at most 2,000 files and 512 MiB".to_owned())),
            (Some(_), Some(c)) => match (&facts[c].unreadable, &nodes[c].doc) {
                (Some(why), _) => Some((if facts[c].missing { State::Missing } else { State::Unreadable }, why.clone())),
                (None, None) => Some((State::Unreadable, "it can't be read as a design".to_owned())),
                _ => None,
            },
        };
        let (Some(e), Some(c), None) = (edge, file, &problem) else {
            if let Some((state, why)) = problem {
                self.problem(at, state, why);
            }
            return;
        };
        let (Some(doc), Some(link), Some(read)) = (nodes[c].doc.as_ref(), up.doc.links.get(&component), nodes[c].read.as_ref()) else {
            return self.problem(at, State::Unreadable, "it can't be read as a design".to_owned());
        };
        // As the drive judges it: a link with no record of the bytes it read is taken as changed; one an older version saved keeps the
        // whole file's digest.
        let (any, bytes) = (link.importer.is_some(), &read.bytes);
        if link.file_sha256.is_some() && !self.digests.contains_key(&(c, any)) {
            // Its bytes hashed, and its design expanded, read and written again for its content's digest.
            if !self.spend((bytes.len() as u64).saturating_add(facts[c].expanded.saturating_mul(8))) {
                return;
            }
            #[cfg(test)]
            super::DIGESTS.with(|d| d.set(d.get() + 1));
            self.digests.insert((c, any), super::super::FileDigests::of_with_whole(bytes, any, true));
        }
        let holds = link.file_sha256.as_deref().is_some_and(|kept| self.digests.get(&(c, any)).is_some_and(|d| d.matches(kept)));
        // Where the design above has the bodies it was saved with, the link's record is what the model shows below it: bodies an edit
        // could not drive, or a name newly matched, are not the values worked out here. Each value it keeps and each of its design's
        // parameters is looked at, and each expression worked out again.
        let Some(k) = self.costs(c + 1, doc) else { return };
        if !self.named(c + 1, doc) || (up.as_saved && !self.spend(link_bytes(link).saturating_add(k.p).saturating_add(k.names))) {
            return;
        }
        let names = self.names.get(&(c + 1));
        let kept = up.as_saved && {
            // The names it takes by name, as the drive finds them: those it recorded, else its design's own.
            let units = link.parameter_units.iter().map(|(n, u)| (n.as_str(), Kind::from_unit(u), u.as_str()));
            let own = settable_in(doc, names).filter(|_| link.parameter_units.is_empty()).map(|p| (p.name.as_str(), p.kind(), p.unit.as_str()));
            matches_newly(&up.host, link, units.chain(own)) || (drives(link) && values_changed(&up.host, link) != Ok(false))
        };
        let changed = up.changed || !holds || kept;
        let worked = match self.work_out(c, doc, link, up, k) {
            Some(Ok(worked)) => worked,
            Some(Err(why)) => return self.problem(at, State::NotWorkedOut, why),
            None => return,
        };
        let files = [&up.files[..], &[c]].concat();
        let stop = e.named_otherwise.then_some("reached through a symbolic link: its links resolve from another folder");
        let (host, uncertain, as_saved) = (worked.host, worked.uncertain, !drives(link));
        let mut frame = Frame { at, file: c + 1, doc, host, uncertain, groups: BTreeMap::new(), changed, depth, files, stop, as_saved };
        let given = Passing { up, link, took: &worked.took, plain: &worked.plain, by_rule: &worked.by_rule };
        frame.groups = self.rows_at(&frame, Some(given));
        self.finish(at, if changed { State::ChangedSinceRead } else { State::Current });
        self.below(&frame);
        self.text = self.text.saturating_sub(usize::try_from(worked.held).unwrap_or(usize::MAX));
    }

    /// The placement `at` once its rows are made: `state`, unless the listing was cut off first.
    fn finish(&mut self, at: usize, state: State) {
        if self.cut.is_none()
            && let Some(place) = self.places.get_mut(at)
        {
            place.state = state;
        }
    }

    /// The values `link` gives `doc` (the file `c`, whose calls cost `k`) at a placement below `up`, as the drive works them out, without
    /// building it. Each call on the design is charged before it is made. `None`: past the budget.
    fn work_out(&mut self, c: usize, doc: &'a Document, link: &DesignLink, up: &Frame<'a>, k: Costs) -> Option<std::result::Result<Worked, String>> {
        let shown = file_name(&self.facts[c].path);
        // Its plain values, then the names it works out and gives as the drive finds them, each searched among its design's parameters and
        // its expression worked out, and how each was given kept: the link's text, three times, and its parameters, twice.
        if !self.spend(
            (shown.len() as u64).saturating_add(link_bytes(link).saturating_mul(3)).saturating_add(k.p.saturating_mul(2)).saturating_add(k.names),
        ) {
            return None;
        }
        // The rules that drive a parameter, as the last evaluation of them found: the link's values may undo a match.
        let mut by_rule = BTreeSet::new();
        let driven = |traces: Vec<solidcraft_doc::config::RuleTrace>| -> BTreeSet<String> {
            traces
                .into_iter()
                .filter(|t| t.matched)
                .filter_map(|t| match t.effect {
                    solidcraft_doc::config::RuleEffect::DriveParameter { parameter, .. } => Some(parameter),
                    _ => None,
                })
                .collect()
        };
        let mut evaluated = Cow::Borrowed(doc);
        // The bytes its expressions grew by, which each evaluation of it after reads.
        let mut grown = 0u64;
        if let Some(row) = link.configuration {
            if !self.spend(1 + doc.configs.rows.len() as u64) {
                return None;
            }
            if doc.configs.row_identity(row) != link.configuration_identity {
                return Some(Err(format!("{shown}: configuration `{row}` was replaced; select a configuration again")));
            }
            let (cells, bytes) = doc
                .configs
                .rows
                .iter()
                .find(|r| r.id == row)
                .map_or((0, 0), |r| (r.cells.len() as u64, r.cells.iter().map(|c| c.len() as u64).sum::<u64>()));
            // The design copied, then its row applied with its rules, in one call: each call after it reads what the row and the rules'
            // values add.
            if !self.spend(k.s.saturating_add(k.grown(bytes).configuration(cells, bytes))) {
                return None;
            }
            grown = grown.saturating_add(bytes).saturating_add(k.rules);
            match evaluated.to_mut().apply_configuration_with_trace(row) {
                Ok(traces) => by_rule = driven(traces),
                Err(e) => return Some(Err(format!("{shown}: {e}"))),
            }
        }
        let plain = plain_values(link);
        let given = link_values(evaluated.as_ref(), self.names.get(&(c + 1)), link, plain.clone(), false, &up.host, &shown);
        let (applied, took) = match given {
            Ok((applied, took)) => (applied, took.into_iter().map(|(n, t)| (n.to_owned(), t)).collect::<BTreeMap<_, _>>()),
            Err(e) => return Some(Err(e.to_string())),
        };
        if !applied.is_empty() {
            let bytes = applied.iter().map(|(n, v)| (n.len() + v.len()) as u64).sum::<u64>();
            // The design copied when it is not yet, then the values set with its rules, in one call.
            let copy = if matches!(evaluated, Cow::Borrowed(_)) { k.s } else { 0 };
            if !self.spend(copy.saturating_add(k.grown(grown.saturating_add(bytes)).apply(applied.len() as u64, bytes))) {
                return None;
            }
            grown = grown.saturating_add(bytes).saturating_add(k.rules);
            let pairs: Vec<(String, String)> = applied.into_iter().collect();
            match evaluated.to_mut().set_parameters_within_limits(&pairs) {
                Ok(traces) => by_rule = driven(traces),
                Err(e) => return Some(Err(format!("{shown}: {e}"))),
            }
        }
        // Only a build measures its dimensions; a value taken from one above that is not known is not known here either.
        let reads = |n: &String, t: &Took| match t {
            Took::Named => up.uncertain.contains(n),
            Took::Expression => link.parameter_expressions.get(n).is_some_and(|e| expr::references(e).iter().any(|r| up.uncertain.contains(r))),
            Took::NamedKept(_) => false,
        };
        // On the design as its configuration and its link make it: an expression either replaced reads other names, so its readers are
        // its own, worked out again.
        let as_read = matches!(evaluated, Cow::Borrowed(_));
        if !self.spend(k.meas) {
            return None;
        }
        let seeds = measured(&evaluated).map(str::to_owned).chain(took.iter().filter(|(n, t)| reads(n, t)).map(|(n, _)| n.clone())).collect();
        let fresh = if as_read { 0 } else { k.m.saturating_add(grown) };
        let uncertain = self.closure(as_read.then_some(c + 1), &evaluated, seeds, fresh);
        let mut held = uncertain.iter().map(|n| 24 + n.len() as u64).sum::<u64>();
        if self.cut.is_some() || !self.keep(k.rules, held) {
            return None;
        }
        if evaluated.configs.rules.iter().any(|r| r.enabled && r.parameter_references().iter().any(|n| uncertain.contains(n))) {
            return Some(Err(format!("a rule of {shown} reads a value which only building the design gives here")));
        }
        // Its parameters evaluated, as the design its link makes: as read, once for its file, and copied for each placement.
        let host = if as_read {
            if !self.hosts.contains_key(&c) {
                if !self.spend(k.m.saturating_add(k.p)) || !self.keep(0, k.h) {
                    return None;
                }
                let host = Host::of_doc(doc);
                let size = host.values.keys().chain(&host.user).map(|n| 33 + n.len() as u64).sum::<u64>();
                self.hosts.insert(c, (size, host));
            }
            // A placement's copy, kept until its placements below are listed.
            let size = self.hosts.get(&c).map_or(0, |h| h.0);
            held = held.saturating_add(size);
            self.keep(size, size).then(|| self.hosts.get(&c).map(|h| h.1.clone())).flatten()?
        } else {
            held = held.saturating_add(k.h);
            if !self.spend(k.m.saturating_add(grown).saturating_add(k.p)) || !self.keep(0, k.h) {
                return None;
            }
            Host::of_doc(&evaluated)
        };
        Some(Ok(Worked { host, took, plain, by_rule, uncertain, held }))
    }

    /// `seeds` and every parameter of `doc` that reads one of them, at any remove. `file`: the file `doc` is as read, whose index's
    /// readers are used; otherwise its readers are worked out for it, charged `fresh` first. Each reference is a step of work, counted as it
    /// is followed: past the budget the listing stops, and no row is made from what was found.
    fn closure(&mut self, file: Option<usize>, doc: &Document, seeds: Vec<String>, fresh: u64) -> BTreeSet<String> {
        if seeds.is_empty() {
            return BTreeSet::new();
        }
        let own;
        let readers = match file {
            Some(file) => {
                if !self.indexed(file, doc) {
                    return BTreeSet::new();
                }
                match self.index.get(&file) {
                    Some(index) => index.readers(),
                    None => return BTreeSet::new(),
                }
            }
            None => {
                if !self.spend(fresh) {
                    return BTreeSet::new();
                }
                own = doc.reader_index();
                &own
            }
        };
        // Names borrowed from the readers, each queued once: each name looked up, compared and copied by its bytes.
        let mut seen: BTreeSet<&str> = seeds.iter().map(String::as_str).collect();
        let mut todo: Vec<&str> = seen.iter().copied().collect();
        let (mut steps, left) = (seeds.len() as u64, self.work);
        let depth = |seen: &BTreeSet<&str>| 1 + u64::from((2 + seen.len()).ilog2());
        'walk: while let Some(n) = todo.pop() {
            steps = steps.saturating_add((1 + n.len() as u64).saturating_mul(depth(&seen)));
            for r in readers.of(n) {
                steps = steps.saturating_add((1 + r.len() as u64).saturating_mul(depth(&seen)));
                if steps > left {
                    break 'walk;
                }
                if seen.insert(r) {
                    todo.push(r);
                }
            }
        }
        let out: BTreeSet<String> = if steps > left { BTreeSet::new() } else { seen.into_iter().map(str::to_owned).collect() };
        if !self.spend(steps) {
            return BTreeSet::new();
        }
        out
    }

    /// The rows of the parameters of `frame`'s design: each its own, or one of the row above it that it takes by name.
    fn rows_at(&mut self, frame: &Frame<'a>, given: Option<Passing<'_, 'a>>) -> BTreeMap<&'a str, usize> {
        let doc = frame.doc;
        // Its parameters found, its text parameters' names in one index, and sorted by name.
        let n = (doc.params.len() + doc.text_params.len()) as u64;
        let names: u64 = doc.params.iter().map(|p| p.name.len() as u64).sum();
        if !self.named(frame.file, doc) || !self.spend(n.saturating_add(names.saturating_mul(1 + u64::from(n.max(1).ilog2())))) {
            return BTreeMap::new();
        }
        let mut params: Vec<_> = settable_in(doc, self.names.get(&frame.file)).collect();
        params.sort_by(|a, b| a.name.cmp(&b.name));
        let mut groups = BTreeMap::new();
        for p in params {
            let n = p.name.as_str();
            let took = given.as_ref().and_then(|g| g.took.get(n));
            let above = given.as_ref().and_then(|g| g.up.groups.get(n).copied());
            let ruled = given.as_ref().is_some_and(|g| g.by_rule.contains(n));
            if let (Some(Took::Named), Some(row), false) = (took, above, ruled) {
                if !self.fits(ENTRY, 1) {
                    break;
                }
                self.rows[row].passed_to.push(frame.at);
                groups.insert(n, row);
                continue;
            }
            let (mut set_by, mut kept) = (None, None);
            if let Some(g) = &given {
                let by = g.up.at;
                kept = match took {
                    Some(Took::NamedKept(why)) => Some(why.clone()),
                    Some(Took::Named) if ruled => Some("a rule of its design drives it".to_owned()),
                    _ if g.link.parameters_by_name && g.link.parameters_kept.contains(n) && g.up.host.user.contains(n) => {
                        Some("its link keeps its own value".to_owned())
                    }
                    _ => None,
                };
                set_by = match (took, g.plain.get(n)) {
                    (Some(Took::Expression), _) => g.link.parameter_expressions.get(n).map(|e| SetBy { placement: by, expression: e.clone() }),
                    (None, Some(v)) => Some(SetBy { placement: by, expression: v.clone() }),
                    _ => None,
                };
            }
            if let (Some(why), Some(row)) = (kept, above) {
                if !self.fits(sized(&[&why]) + ENTRY, 1) {
                    break;
                }
                self.rows[row].kept_own_in.push(KeptOwn { placement: frame.at, why });
            }
            let value = frame.host.values.get(n).filter(|_| !frame.uncertain.contains(n));
            let why = if frame.uncertain.contains(n) {
                Some(MEASURED.to_owned())
            } else {
                value.is_none().then(|| "its expression doesn't work out".to_owned())
            };
            let set_text = set_by.as_ref().map_or("", |s| s.expression.as_str());
            if !self.fits(sized(&[n, &p.expr, &p.unit, set_text, why.as_deref().unwrap_or("")]) + ROW, 1) {
                break;
            }
            let state = match (value, frame.changed) {
                (None, _) => State::NotWorkedOut,
                (Some(_), true) => State::ChangedSinceRead,
                (Some(_), false) => State::Current,
            };
            groups.insert(n, self.rows.len());
            self.rows.push(ParameterRow {
                name: Some(n.to_owned()),
                value: value.map(|v| expr::round_reported(expr::reported_value(*v))),
                display_value: value.map(|v| expr::round_reported(expr::value_in_unit(*v, &p.unit))),
                unit: p.unit.clone(),
                expression: p.expr.clone(),
                state,
                why,
                defined_in: frame.at,
                set_by,
                ..ParameterRow::default()
            });
        }
        groups
    }

    /// One row for a placement that can't be read or worked out, with nothing below it.
    fn problem(&mut self, at: usize, state: State, why: String) {
        self.places[at].state = state;
        let fits = self.fits(sized(&[&why]) + ROW, 1);
        if state == State::Truncated {
            self.stop("not every design file was read: one listing reads at most 2,000 files and 512 MiB");
        }
        if fits {
            self.rows.push(ParameterRow { state, why: Some(why), defined_in: at, ..ParameterRow::default() });
        }
    }

    /// How many features use each row's parameter, in each design that defines or receives it, from each design's index.
    fn used_by(&mut self) {
        let (s, nodes) = (self.s, self.nodes);
        for i in 0..self.rows.len() {
            let Some(name) = self.rows[i].name.clone() else { continue };
            // Its name copied, and the files of its placements collected and sorted.
            let places = 1 + self.rows[i].passed_to.len() as u64;
            if !self.spend((name.len() as u64).saturating_add(places.saturating_mul(1 + u64::from(places.ilog2())))) {
                return;
            }
            let mut files: Vec<usize> =
                std::iter::once(self.rows[i].defined_in).chain(self.rows[i].passed_to.iter().copied()).filter_map(|p| self.places[p].file).collect();
            files.sort_unstable();
            files.dedup();
            for file in files {
                let doc = match file {
                    0 => Some(&*s.doc),
                    f => nodes.get(f - 1).and_then(|n| n.doc.as_ref()),
                };
                let Some(doc) = doc else { continue };
                // Counted on its own: a listing cut off still says where its rows are used.
                self.entries = self.entries.saturating_add(1);
                self.text = self.text.saturating_add(ENTRY);
                if self.entries > MAX_ENTRIES || self.text > MAX_TEXT || !going(&()) {
                    return self.stop(MORE);
                }
                if !self.indexed(file, doc) {
                    return;
                }
                let Some(index) = self.index.get(&file) else { return };
                let Some(found) = index.features_reading(&name, &mut self.work) else {
                    return self.stop(WORK);
                };
                // Tests: the index answers as the scan of every feature does.
                #[cfg(test)]
                assert_eq!(found, doc.features_reading(&name, &doc.reader_index(), &mut u64::MAX.clone()).unwrap_or_default(), "{name}");
                let features = found.len();
                self.rows[i].used_by.push(UsedBy { file, features });
            }
        }
    }
}

/// What the calls the listing makes on one design cost, by its size: the bound each call is charged before it is made.
#[derive(Clone, Copy, Debug)]
struct Costs {
    /// A copy of the design: the bytes its file expands to.
    s: u64,
    /// An evaluation of its parameters, or a pass over what its expressions read ([`Document::reference_steps`]).
    m: u64,
    /// Its parameters and text parameters, and the bytes of their names and units.
    p: u64,
    names: u64,
    /// Its features.
    f: u64,
    /// What a search of it for one name or feature looks at: its parameters, features, constraints, components, joints and columns.
    n: u64,
    /// Its configuration rules' text, and how many there are and drive a parameter.
    rules: u64,
    r: u64,
    drives: u64,
    /// The sketches a change can solve again, each charged its size for each dimension that reads its own driven dimension.
    solves: u64,
    /// Its sketches' measured dimensions, by name.
    meas: u64,
    /// What an evaluation of its parameters keeps: each parameter, named input and driven dimension by name with its value, and its
    /// parameters' names again.
    h: u64,
}

impl Costs {
    fn of(doc: &Document, copy: Option<u64>) -> Costs {
        let m = doc.reference_steps().saturating_add(doc.text_params.iter().map(|t| (1 + t.name.len() + t.text.len()) as u64).sum());
        let f = doc.features.len() as u64;
        let (mut n, mut solves, mut meas) = ((doc.params.len() + doc.text_params.len()) as u64 + f, 0u64, f);
        let kept = |n: &String| 33 + n.len() as u64;
        let mut h = doc.params.iter().map(|p| 2 * kept(&p.name)).fold(0, u64::saturating_add);
        for f in &doc.features {
            h = h.saturating_add(f.param_names.iter().map(kept).sum());
            let FeatureKind::Sketch { sketch, .. } = &f.kind else { continue };
            let size = sketch_size(sketch);
            n = n.saturating_add(size);
            // Its dimensions looked at, and the names of those it measures copied.
            let driven = sketch.driven_dimension_params();
            h = h.saturating_add(driven.iter().copied().map(kept).sum());
            meas = meas.saturating_add(size).saturating_add(driven.iter().map(|d| 1 + d.len() as u64).sum());
            if !driven.is_empty() {
                let users = sketch.constraints.iter().filter(|c| !c.driven && c.param.is_some()).count() as u64;
                solves = solves.saturating_add(users.saturating_add(1).saturating_mul(size));
            }
        }
        n = n.saturating_add((doc.components.len() + doc.occurrences.len() + doc.assembly.joints.len() + doc.configs.columns.len()) as u64);
        let rules = doc.configs.rules.iter().filter(|_| copy.is_some()).map(rule_bytes).fold(0u64, u64::saturating_add);
        n = n.saturating_add(doc.configs.rules.len() as u64);
        // Each unit is read, and a name found by name is its first parameter's: that unit is read for each of the parameters of its name.
        let mut first = BTreeMap::new();
        let drives =
            doc.configs.rules.iter().filter(|r| r.enabled && matches!(r.effect, solidcraft_doc::config::RuleEffect::DriveParameter { .. })).count()
                as u64;
        Costs {
            s: copy.unwrap_or(m),
            m,
            p: (doc.params.len() + doc.text_params.len()) as u64,
            names: doc.params.iter().map(|p| (p.name.len() + p.unit.len() + *first.entry(&p.name).or_insert(p.unit.len())) as u64).sum(),
            f,
            n,
            rules,
            r: doc.configs.rules.len() as u64,
            drives,
            solves,
            meas,
            h,
        }
    }

    /// The same calls on the design once its expressions have grown by `g` bytes.
    fn grown(&self, g: u64) -> Costs {
        Costs { s: self.s.saturating_add(g), m: self.m.saturating_add(g), ..*self }
    }

    /// An atomic change of `k` values of `b` bytes: the design copied, evaluated before and after, each value searched for, and the check of
    /// its driven dimensions, with the solves it can make.
    fn atomic(&self, k: u64, b: u64) -> u64 {
        [self.s, self.m.saturating_mul(3), k.saturating_mul(self.n), b, self.n, self.solves].into_iter().fold(0, u64::saturating_add)
    }

    /// Its rules evaluated: read and checked, its parameters evaluated and their names listed twice, each rule's condition with the
    /// searches it makes, and each drive's atomic change and evaluation after it, on the design as the rules' values make it.
    fn rules(&self) -> u64 {
        let after = self.grown(self.rules);
        let drive = after.atomic(1, self.rules).saturating_add(after.m);
        [self.rules.saturating_mul(2), self.m.saturating_mul(3), self.r.saturating_mul(self.n), self.drives.saturating_mul(drive)]
            .into_iter()
            .fold(0, u64::saturating_add)
    }

    /// Its configuration row of `k` cells and `b` bytes applied: the design copied, each rule and column with the search it makes, the
    /// row's values changed at once, its rules evaluated, and its bodies' names and looks put back.
    fn configuration(&self, k: u64, b: u64) -> u64 {
        [self.s, self.r.saturating_mul(self.f), k.saturating_mul(self.n), b, self.atomic(k, b), self.rules(), self.n.saturating_mul(2)]
            .into_iter()
            .fold(0, u64::saturating_add)
    }

    /// `k` values of `b` bytes set within its limits: the design copied, the values changed at once, and its rules evaluated.
    fn apply(&self, k: u64, b: u64) -> u64 {
        [self.s, self.atomic(k, b), self.rules()].into_iter().fold(0, u64::saturating_add)
    }
}

/// The bytes of a rule's text: its names, condition and effect.
fn rule_bytes(r: &solidcraft_doc::config::ConfigRule) -> u64 {
    let refs: u64 = r.parameter_references().iter().map(|n| 1 + n.len() as u64).sum();
    let effect = serde_json::to_vec(&r.effect).map_or(0, |v| v.len() as u64);
    let condition = serde_json::to_vec(&r.condition).map_or(0, |v| v.len() as u64);
    [64, r.id.len() as u64, r.name.len() as u64, refs, effect, condition].into_iter().fold(0, u64::saturating_add)
}

/// The bytes of what a link gives and keeps: its values, expressions, units and kept names.
fn link_bytes(link: &DesignLink) -> u64 {
    let pairs = |m: &BTreeMap<String, String>| m.iter().map(|(k, v)| (2 + k.len() + v.len()) as u64).sum::<u64>();
    let kept = link.parameters_kept.iter().map(|k| 1 + k.len() as u64).sum::<u64>();
    1 + pairs(&link.parameters) + pairs(&link.parameter_expressions) + pairs(&link.parameter_units) + kept
}

/// What a sketch holds, the bytes of its saved text: what its solve and a look at its dimensions go through.
fn sketch_size(sketch: &solidcraft_sketch::Sketch) -> u64 {
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(b.len() as u64);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, sketch).map_or(u64::MAX, |()| count.0)
}

/// The bytes the reply writes `parts` in, with the escapes JSON adds.
pub(super) fn sized(parts: &[&str]) -> usize {
    parts
        .iter()
        .flat_map(|p| p.bytes())
        .map(|b| match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0..0x20 => 6,
            _ => 1,
        })
        .sum::<usize>()
        + 2 * parts.len()
}

/// What a row, a placement and an entry of one (a placement it is passed to or kept in, a design it is used in) take in the reply beyond
/// their text: their fields' names and numbers.
const ROW: usize = 256;
const PLACE: usize = 128;
const ENTRY: usize = 32;

/// What a placement's link gives its design: what its rows are worked out from.
struct Passing<'g, 'a> {
    up: &'g Frame<'a>,
    link: &'g DesignLink,
    took: &'g BTreeMap<String, Took>,
    plain: &'g BTreeMap<String, String>,
    by_rule: &'g BTreeSet<String>,
}

/// The parameters of `doc` a link can set, as the drive's `settable` judges each, with its text parameters' names found in `names`.
fn settable_in<'d>(doc: &'d Document, names: Option<&Names>) -> impl Iterator<Item = &'d solidcraft_doc::Param> {
    doc.params.iter().enumerate().filter(move |&(i, p)| !p.model && !text_at(doc, names, Some(i), p)).map(|(_, p)| p)
}

/// The dimensions a sketch of `doc` measures, by their parameter names.
fn measured(doc: &Document) -> impl Iterator<Item = &str> {
    doc.features.iter().flat_map(measured_in)
}

fn measured_in(f: &solidcraft_doc::Feature) -> impl Iterator<Item = &str> {
    let names = match &f.kind {
        FeatureKind::Sketch { sketch, .. } => sketch.driven_dimension_params(),
        _ => Vec::new(),
    };
    names.into_iter().map(String::as_str)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "component_link_all_designs_tests.rs"]
mod tests;
