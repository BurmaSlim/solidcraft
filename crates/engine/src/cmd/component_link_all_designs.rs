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
use solidcraft_doc::{DesignLink, Document, FeatureKind, ParamReaders};

use super::super::parameters::{Host, MAX_DEPTH, Took, drives, link_values, matches_newly, plain_values, values_changed};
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
    readers: BTreeMap<usize, ParamReaders>,
    /// Each file's digests, by whether an importer reads it: worked out once, which reads all a container's parts, within what the listing
    /// keeps of its files.
    digests: BTreeMap<(usize, bool), super::super::FileDigests>,
    /// The bytes each file expands to.
    sizes: BTreeMap<usize, u64>,
    work: u64,
    entries: usize,
    text: usize,
    cut: Option<String>,
}

pub(in crate::cmd) fn all_designs(s: &mut Session, p: &Value) -> Result<Value> {
    let component = match p.get("component") {
        None | Some(Value::Null) => None,
        Some(_) => {
            let comp = super::super::component_key(s, p, "component", CMD)?;
            s.doc.links.contains_key(&comp).then_some(comp).map(Some).ok_or_else(|| bad(CMD, "that component links no design file"))?
        }
    };
    // A copy of the design answering this keeps its file as `source_path`: its links resolve from there.
    let path = s.path.clone().or_else(|| s.source_path.clone());
    let own = path.as_deref().and_then(opened_file);
    let (open, by_file) = (own.iter().cloned().collect(), BTreeMap::new());
    let given = Given { open: &open, tabs: &[], by_file: &by_file, listing: true };
    let (nodes, facts, edges, _) = read_all(&s.doc, path.as_deref(), &given, own.as_ref());
    let mut children: BTreeMap<Option<usize>, Vec<&Edge>> = BTreeMap::new();
    // A file read twice through its names gives its links twice.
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
        readers: BTreeMap::new(),
        digests: BTreeMap::new(),
        sizes: BTreeMap::new(),
        work: BUDGET,
        entries: 0,
        // The files' names are in the reply too.
        text: facts.iter().map(|f| f.path.len()).sum(),
        cut: None,
    };
    walk.run();
    if edges.len() >= super::MAX_LISTED_LINKS {
        walk.stop("the designs hold more than one listing gives: list a component or filter the names");
    }
    walk.used_by();
    if solidcraft_doc::progress::cancelled() {
        return Err(EngineError::Cancelled(CMD.into()));
    }
    let files = std::iter::once(path).chain(facts.iter().map(|f| Some(f.path.clone()))).collect();
    let (places, mut rows, why) = (walk.places, walk.rows, walk.cut);
    // Only the rows asked for; every placement stays, for the rows to name.
    let filter = p.get("filter").and_then(Value::as_str).map(str::to_lowercase).filter(|f| !f.is_empty());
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
                self.stop("the designs take more work to list than one listing does");
                false
            }
        }
    }

    fn stop(&mut self, why: &str) {
        self.cut.get_or_insert_with(|| why.to_owned());
    }

    /// Whether the text and entries of a row or a placement still fit, counting them.
    fn fits(&mut self, text: usize, entries: usize) -> bool {
        (self.text, self.entries) = (self.text.saturating_add(text), self.entries.saturating_add(entries));
        if self.text > MAX_TEXT || self.entries > MAX_ENTRIES || self.rows.len() >= MAX_ROWS || self.places.len() >= MAX_PLACEMENTS {
            self.stop("the designs hold more than one listing gives: list a component or filter the names");
        }
        self.cut.is_none() && going(&())
    }

    fn run(&mut self) {
        let s = self.s;
        let host = Host::of(s);
        // This design passes the measured values it keeps: where the model measures another, it is not known what the model shows.
        let live = s.model.state().driven_params();
        let shown = |v: &expr::Value| expr::round_reported(expr::reported_value(*v));
        let seeds = measured(&s.doc).filter(|n| live.get(*n).map(shown) != host.values.get(*n).map(shown)).map(str::to_owned).collect();
        let uncertain = self.closure(Some(0), &s.doc, seeds);
        self.places.push(Placement { parent: None, component: None, name: None, file: Some(0), state: State::Current });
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
        self.below(&frame);
    }

    /// Each placement of `frame`'s design's links, in the order of their components' names.
    fn below(&mut self, frame: &Frame<'a>) {
        if !self.kids.contains_key(&frame.file) {
            let doc = frame.doc;
            let key = (frame.file != 0).then(|| frame.file - 1);
            if !self.spend((doc.components.len() + doc.links.len() + self.children.get(&key).map_or(0, Vec::len)) as u64) {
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
        if !self.fits(name.len(), 1) {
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
            state: State::Current,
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
            (Some(e), _) if e.refused.is_some() => Some((State::Unreadable, e.refused.clone().unwrap_or_default())),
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
        let digests = |_: &_| {
            #[cfg(test)]
            super::DIGESTS.with(|d| d.set(d.get() + 1));
            super::super::FileDigests::of_with_whole(bytes, any, true)
        };
        let holds = link.file_sha256.as_deref().is_some_and(|kept| self.digests.entry((c, any)).or_insert_with_key(digests).matches(kept));
        // Where the design above has the bodies it was saved with, the link's record is what the model shows below it: bodies an edit
        // could not drive, or a name newly matched, are not the values worked out here.
        let kept = up.as_saved && {
            self.spend((link.parameters.len() + doc.params.len()) as u64);
            // The names it takes by name, as the drive finds them: those it recorded, else its design's own.
            let units = link.parameter_units.iter().map(|(n, u)| (n.as_str(), Kind::from_unit(u), u.as_str()));
            let own = settable_in(doc).filter(|_| link.parameter_units.is_empty()).map(|p| (p.name.as_str(), p.kind(), p.unit.as_str()));
            matches_newly(&up.host, link, units.chain(own)) || (drives(link) && values_changed(&up.host, link) != Ok(false))
        };
        let changed = up.changed || !holds || kept;
        if changed {
            self.places[at].state = State::ChangedSinceRead;
        }
        let worked = match self.work_out(c, doc, link, up, &read.bytes) {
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
        self.below(&frame);
    }

    /// The values `link` gives `doc` (the file `c`) at a placement below `up`, as the drive works them out, without building it. `None`:
    /// past the budget.
    fn work_out(
        &mut self,
        c: usize,
        doc: &'a Document,
        link: &DesignLink,
        up: &Frame<'a>,
        bytes: &[u8],
    ) -> Option<std::result::Result<Worked, String>> {
        // The drive asks of each parameter it matches or is given whether it is a text one, by a search of the text parameters.
        let (params, rules, texts) = (doc.params.len() as u64, doc.configs.rules.len() as u64, doc.text_params.len() as u64 + 1);
        let given = (link.parameter_expressions.len() + link.parameters.len()) as u64;
        let by_name = if link.parameters_by_name { params.saturating_mul(params.saturating_add(texts)) } else { given.saturating_mul(texts) };
        let names = doc.features.iter().map(|f| f.name.len() as u64 * measured_in(f).count() as u64).sum::<u64>();
        if !self.spend(params.saturating_mul(rules + 2).saturating_add(by_name).saturating_add(names)) {
            return None;
        }
        let shown = file_name(&self.facts[c].path);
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
        // A configuration, and then the link's values, each copy the design twice: as large as the file expands to.
        let copies = 2 * *self.sizes.entry(c).or_insert_with(|| solidcraft_io::design_expanded_size(bytes));
        let mut evaluated = Cow::Borrowed(doc);
        if let Some(row) = link.configuration {
            if !self.spend(copies) {
                return None;
            }
            if doc.configs.row_identity(row) != link.configuration_identity {
                return Some(Err(format!("{shown}: configuration `{row}` was replaced; select a configuration again")));
            }
            match evaluated.to_mut().apply_configuration_with_trace(row) {
                Ok(traces) => by_rule = driven(traces),
                Err(e) => return Some(Err(format!("{shown}: {e}"))),
            }
        }
        let plain = plain_values(link);
        let (applied, took) = match link_values(evaluated.as_ref(), link, plain.clone(), false, &up.host, &shown) {
            Ok((applied, took)) => (applied, took.into_iter().map(|(n, t)| (n.to_owned(), t)).collect::<BTreeMap<_, _>>()),
            Err(e) => return Some(Err(e.to_string())),
        };
        if !applied.is_empty() {
            if !self.spend(copies) {
                return None;
            }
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
        // On the design as its configuration and its link make it: an expression either replaced reads other names.
        let as_read = matches!(evaluated, Cow::Borrowed(_));
        let seeds = measured(&evaluated).map(str::to_owned).chain(took.iter().filter(|(n, t)| reads(n, t)).map(|(n, _)| n.clone())).collect();
        let uncertain = self.closure(as_read.then_some(c + 1), &evaluated, seeds);
        if evaluated.configs.rules.iter().any(|r| r.enabled && r.parameter_references().iter().any(|n| uncertain.contains(n))) {
            return Some(Err(format!("a rule of {shown} reads a value which only building the design gives here")));
        }
        Some(Ok(Worked { host: Host::of_doc(&evaluated), took, plain, by_rule, uncertain }))
    }

    /// `seeds` and every parameter of `doc` that reads one of them, at any remove. `file`: the file `doc` is as read, whose readers are
    /// kept. Each reference is a step of work, and the budget is asked before each name's readers are followed: past it the listing
    /// stops, and no row is made from what was found.
    fn closure(&mut self, file: Option<usize>, doc: &Document, seeds: Vec<String>) -> BTreeSet<String> {
        if seeds.is_empty() {
            return BTreeSet::new();
        }
        let fresh;
        let readers = match file {
            Some(file) => &*self.readers.entry(file).or_insert_with(|| doc.reader_index()),
            None => {
                fresh = doc.reader_index();
                &fresh
            }
        };
        // Names borrowed from the readers, each queued once.
        let mut seen: BTreeSet<&str> = seeds.iter().map(String::as_str).collect();
        let mut todo: Vec<&str> = seen.iter().copied().collect();
        let mut steps = 0u64;
        while let Some(n) = todo.pop().filter(|_| steps <= self.work) {
            for r in readers.of(n) {
                steps += 1;
                if seen.insert(r) {
                    todo.push(r);
                }
            }
        }
        let out = seen.into_iter().map(str::to_owned).collect();
        self.spend(steps);
        out
    }

    /// The rows of the parameters of `frame`'s design: each its own, or one of the row above it that it takes by name.
    fn rows_at(&mut self, frame: &Frame<'a>, given: Option<Passing<'_, 'a>>) -> BTreeMap<&'a str, usize> {
        let doc = frame.doc;
        if !self.spend((doc.params.len() + doc.text_params.len()) as u64) {
            return BTreeMap::new();
        }
        let mut params: Vec<_> = settable_in(doc).collect();
        params.sort_by(|a, b| a.name.cmp(&b.name));
        let mut groups = BTreeMap::new();
        for p in params {
            let n = p.name.as_str();
            let took = given.as_ref().and_then(|g| g.took.get(n));
            let above = given.as_ref().and_then(|g| g.up.groups.get(n).copied());
            let ruled = given.as_ref().is_some_and(|g| g.by_rule.contains(n));
            if let (Some(Took::Named), Some(row), false) = (took, above, ruled) {
                if !self.fits(0, 1) {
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
                if !self.fits(why.len(), 1) {
                    break;
                }
                self.rows[row].kept_own_in.push(KeptOwn { placement: frame.at, why });
            }
            let text = n.len() + p.expr.len() + p.unit.len() + set_by.as_ref().map_or(0, |s| s.expression.len());
            if !self.fits(text, 1) {
                break;
            }
            let value = frame.host.values.get(n).filter(|_| !frame.uncertain.contains(n));
            let why = if frame.uncertain.contains(n) {
                Some(MEASURED.to_owned())
            } else {
                value.is_none().then(|| "its expression doesn't work out".to_owned())
            };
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
        if state == State::Truncated {
            self.stop("not every design file was read: one listing reads at most 2,000 files and 512 MiB");
        }
        if self.fits(why.len(), 1) || state == State::Truncated {
            self.rows.push(ParameterRow { state, why: Some(why), defined_in: at, ..ParameterRow::default() });
        }
    }

    /// How many features use each row's parameter, in each design that defines or receives it.
    fn used_by(&mut self) {
        let (s, nodes) = (self.s, self.nodes);
        for i in 0..self.rows.len() {
            let Some(name) = self.rows[i].name.clone() else { continue };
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
                if self.entries > MAX_ENTRIES || !going(&()) {
                    return self.stop("the designs hold more than one listing gives: list a component or filter the names");
                }
                let readers = self.readers.entry(file).or_insert_with(|| doc.reader_index());
                let Some(features) = doc.features_reading(&name, readers, &mut self.work).map(|f| f.len()) else {
                    return self.stop("the designs take more work to list than one listing does");
                };
                self.rows[i].used_by.push(UsedBy { file, features });
            }
        }
    }
}

/// What a placement's link gives its design: what its rows are worked out from.
struct Passing<'g, 'a> {
    up: &'g Frame<'a>,
    link: &'g DesignLink,
    took: &'g BTreeMap<String, Took>,
    plain: &'g BTreeMap<String, String>,
    by_rule: &'g BTreeSet<String>,
}

/// The parameters of `doc` a link can set, as the drive's `settable` judges each, with its text parameters' names found in one index.
fn settable_in(doc: &Document) -> impl Iterator<Item = &solidcraft_doc::Param> {
    let texts: BTreeSet<&str> = doc.text_params.iter().map(|t| t.name.as_str()).collect();
    doc.params.iter().filter(move |p| !p.model && !solidcraft_doc::text_params::is_text_unit(&p.unit) && !texts.contains(p.name.as_str()))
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
