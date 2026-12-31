use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::{Caller, FileFacts, PlacementFacts, Plan, Prepared, Request, TAB_CHANGED, TabSnapshot, adopt_link_values, decide, prepare, publish};
use crate::Session;
use crate::schema::component_write_values::{WriteReason, WriteState};

// The issue's list of reasons, in its order: the test's own, so the expected reason does not come from the code's.
const ORDER: [WriteReason; 12] = [
    WriteReason::Unreadable,
    WriteReason::KeptBodies,
    WriteReason::NotAsRead,
    WriteReason::NamedOtherwise,
    WriteReason::Newer,
    WriteReason::Signed,
    WriteReason::OpenInTab,
    WriteReason::Configuration,
    WriteReason::Conflict,
    WriteReason::NotChosen,
    WriteReason::DoesNotRebuild,
    WriteReason::NotAsPassed,
];
const TAB: usize = 6;
const CONFLICT: usize = 8;
const REBUILD: usize = 10;
const PASSED: usize = 11;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    Agrees,
    Changes,
    /// A value the file's can't be compared with (a unit this build doesn't know).
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    One,
    /// A second placement asks the same.
    Two,
    /// `h` is a formula in the file: only checked, never written. Two placements.
    Formula,
    /// The first of three placements asks a value that can't be compared, the third 9 mm.
    Three,
    /// Two placements ask values so close that they compare equal; only one of them is as close to the file's own: the first, the second.
    Near,
    NearLast,
    /// Two placements ask values that each compare equal to the file's own, one below it and one above, but not to each other.
    Around,
    AroundLast,
    /// As these two, beside another parameter `w`, which the file holds as 5 mm and is asked 9 mm for.
    AroundBeside,
    AroundLastBeside,
}

/// Whether two lengths are the same, as the issue's comparison has it (to nine digits). Others are never known to be.
fn same(a: &str, b: &str) -> bool {
    let [a, b] = [a, b].map(|v| v.strip_suffix(" mm").and_then(|v| v.parse::<f64>().ok()).unwrap_or(f64::NAN));
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}

/// One generated file: what it is asked, and the reasons it has (by position in [`ORDER`], given in this order).
#[derive(Clone, Debug)]
struct Case {
    asked: Asked,
    reasons: Vec<usize>,
    mode: Mode,
}

impl Case {
    fn has(&self, reason: usize) -> bool {
        self.reasons.contains(&reason)
    }

    fn placements(&self) -> usize {
        match self.mode {
            Mode::Three => 3,
            Mode::One if !self.has(CONFLICT) => 1,
            _ => 2,
        }
    }

    /// What each placement asks of `h`, which the file holds as 5 mm. Those after the first are asked 9 mm by a conflict.
    fn asks(&self) -> Vec<&'static str> {
        let new = match self.asked {
            Asked::Agrees => "5 mm",
            Asked::Changes => "8 mm",
            Asked::Unknown => "8 furlongs",
        };
        let mut asks = vec![new; self.placements()];
        if self.has(CONFLICT) {
            asks[1] = "9 mm";
        }
        match self.mode {
            Mode::Three => (asks[0], asks[2]) = ("8 furlongs", "9 mm"),
            Mode::Near => asks[..2].copy_from_slice(&["5.000000004 mm", "5.000000008 mm"]),
            Mode::NearLast => asks[..2].copy_from_slice(&["5.000000008 mm", "5.000000004 mm"]),
            Mode::Around | Mode::AroundBeside => asks[..2].copy_from_slice(&["4.999999996 mm", "5.000000004 mm"]),
            Mode::AroundLast | Mode::AroundLastBeside => asks[..2].copy_from_slice(&["5.000000004 mm", "4.999999996 mm"]),
            _ => {}
        }
        asks
    }

    fn beside(&self) -> bool {
        matches!(self.mode, Mode::AroundBeside | Mode::AroundLastBeside)
    }

    /// What a write gives the file: `h` is written when what it holds does not agree with every ask.
    fn changes(&self) -> Vec<(&'static str, Option<&'static str>, &'static str)> {
        let h = self.mode != Mode::Formula && self.asks().iter().any(|ask| !same("5 mm", ask));
        let h = h.then(|| ("h", Some("5 mm"), self.asks()[0]));
        h.into_iter().chain(self.beside().then_some(("w", Some("5 mm"), "9 mm"))).collect()
    }

    fn writes(&self) -> bool {
        !self.changes().is_empty()
    }

    /// The reasons known before anything is prepared. Two asks conflict when both are lengths, they differ and the value is written.
    fn before(&self) -> Vec<usize> {
        let lengths: Vec<_> = self.asks().into_iter().filter(|ask| ask.ends_with(" mm")).collect();
        let conflict = self.changes().iter().any(|c| c.0 == "h") && lengths.windows(2).any(|w| !same(w[0], w[1]));
        let known = self.reasons.iter().copied().filter(|&r| r < REBUILD && r != CONFLICT);
        known.chain(conflict.then_some(CONFLICT)).collect()
    }

    /// The value the saved file would hold for `name`.
    fn held(&self, name: &str) -> &'static str {
        match self.changes().into_iter().find(|c| c.0 == name) {
            None => "5 mm",
            Some((.., new)) if self.has(PASSED) || new.contains("furlongs") => "6 mm",
            Some((.., new)) => new,
        }
    }

    /// What the issue's list says: the first reason in its order, else ready or unchanged.
    fn expected(&self) -> (WriteState, Option<WriteReason>) {
        let mut present = self.before();
        if present.is_empty() {
            present.extend((self.writes() && self.has(REBUILD)).then_some(REBUILD));
            let off = self.asks().iter().any(|ask| !same(ask, self.held("h"))) || (self.beside() && !same("9 mm", self.held("w")));
            present.extend(off.then_some(PASSED));
        }
        match present.into_iter().min() {
            Some(reason) => (WriteState::LeftOut, Some(ORDER[reason])),
            None if self.writes() => (WriteState::Ready, None),
            None => (WriteState::Unchanged, None),
        }
    }

    /// Its facts as file `i`. A reason of one placement goes to the first placement, the second such reason to the second.
    fn facts(&self, i: usize) -> FileFacts {
        let placement = |(k, ask): (usize, &str)| PlacementFacts {
            component: (10 * i + k) as u64,
            name: format!("P{i}{k}"),
            as_read: Some(true),
            asked: [("h".to_string(), ask.to_string())].into(),
            ..PlacementFacts::default()
        };
        let mut f = FileFacts {
            path: format!("{i}.sc"),
            placements: self.asks().into_iter().enumerate().map(placement).collect(),
            chosen: true,
            own: [("h".to_string(), "5 mm".to_string())].into(),
            writable: if self.mode == Mode::Formula { Default::default() } else { ["h".to_string()].into() },
            // Text parameters are passed over wherever they are asked.
            text: ["label".to_string()].into(),
            ..FileFacts::default()
        };
        let mut slot = 0;
        for &reason in &self.reasons {
            let p = &mut f.placements[slot.min(self.placements() - 1)];
            match reason {
                0 => f.unreadable = Some("can't be read".into()),
                1 => p.kept = Some("its file is gone".into()),
                2 => p.as_read = Some(false),
                3 => p.named_otherwise = true,
                4 => f.newer = true,
                5 => f.signed = true,
                TAB => f.in_tab = true,
                7 => p.configuration = true,
                9 => f.chosen = false,
                _ => {}
            }
            slot += usize::from(matches!(reason, 1 | 2 | 3 | 7));
        }
        f.placements[0].asked.insert("label".into(), "\"Door\"".into());
        if self.beside() {
            f.placements[1].asked.insert("w".into(), "9 mm".into());
            f.own.insert("w".into(), "5 mm".into());
            f.writable.insert("w".into());
        }
        // Prepared only where the issue's list lets a file get that far, with values to write.
        if self.before().is_empty() && self.writes() {
            let evaluated = ["h", "w"].map(|name| (name.to_string(), self.held(name).to_string())).into();
            f.prepared = Some(Prepared { fails: self.has(REBUILD).then(|| "feature Box fails".into()), evaluated });
        }
        f
    }
}

/// Every file decides as the issue's list says, alone and beside two others in either order, and its row is the same whatever the
/// others are (each file on its own).
#[test]
fn every_file_and_its_reasons_decide_as_the_issues_list_says() {
    let some = |a| [vec![a]].into_iter().chain((0..ORDER.len()).filter(move |b| *b != a).map(move |b| vec![a, b]));
    let pairs: Vec<Vec<usize>> = [vec![]].into_iter().chain((0..ORDER.len()).flat_map(some)).collect();
    let mut cases = Vec::new();
    for asked in [Asked::Agrees, Asked::Changes, Asked::Unknown] {
        let around = [Mode::Around, Mode::AroundLast, Mode::AroundBeside, Mode::AroundLastBeside];
        for mode in [Mode::One, Mode::Two, Mode::Formula, Mode::Three, Mode::Near, Mode::NearLast].into_iter().chain(around) {
            cases.extend(pairs.iter().map(|reasons| Case { asked, reasons: reasons.clone(), mode }));
        }
    }
    assert!(cases.len() > 2000 && ORDER.iter().all(|r| cases.iter().any(|c| c.expected().1 == Some(*r))), "{}", cases.len());
    for (n, case) in cases.iter().enumerate() {
        let row = &decide(&[case.facts(0)])[0];
        assert_eq!((row.state, row.reason), case.expected(), "{case:?}: {row:?}");
        let changes: Vec<_> = row.changes.iter().map(|c| (c.name.as_str(), c.old.as_deref(), c.new.as_str())).collect();
        assert_eq!(changes, if row.state == WriteState::Ready { case.changes() } else { Vec::new() }, "{case:?}");
        assert_eq!(row.placements.len(), case.placements());
        // A backup a design read here links is the same reason as a tab, with a text naming who links it; a tab's is said first.
        let saying = [
            (true, Some("this design links"), "open in a tab: write from there, or close it"),
            (false, Some("this design links"), "its backup `0.sc.bak` is a file this design links"),
            (false, Some("it links itself"), "its backup `0.sc.bak` is a file it links itself"),
            (false, Some("`1.sc` links"), "its backup `0.sc.bak` is a file `1.sc` links"),
        ];
        for (in_tab, who, said) in saying.into_iter().filter(|_| case.has(TAB)) {
            let row = &decide(&[FileFacts { in_tab, backup_named: who.map(String::from), ..case.facts(0) }])[0];
            assert_eq!((row.state, row.reason), case.expected(), "{case:?} {in_tab}: {row:?}");
            assert!(row.reason != Some(ORDER[TAB]) || row.detail.as_deref() == Some(said), "{row:?}");
        }
        // Beside two other files, whichever comes first.
        let (a, b) = (&cases[(n * 7 + 3) % cases.len()], &cases[(n * 13 + 5) % cases.len()]);
        for group in [[a.facts(1), case.facts(0), b.facts(2)], [b.facts(2), a.facts(1), case.facts(0)]] {
            let rows = decide(&group);
            assert_eq!(rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), ["0.sc", "1.sc", "2.sc"], "path order");
            assert_eq!(format!("{:?}", rows[0]), format!("{row:?}"), "{case:?} beside others");
            assert_eq!([&rows[1], &rows[2]].map(|r| (r.state, r.reason)), [a.expected(), b.expected()]);
        }
    }
}

/// One arrangement of files below a master, for the write set: file `i` is linked by the master when `master` has bit `i`, by file `j`
/// (`j < i`) when `links` has bit `4 * j + i`; every link records its file. `values`: the files a link passes a value to write. `stops`:
/// the files given a reason of their own; `early`: those whose reason comes before `owner_not_written` in the order (`signed`), the
/// others' after it (`not_chosen`). `tabs`: the files open in a tab the call was given, written there: no file records a tab, and a file on
/// disk a tab records is left out (`owner_in_tab`, just before `owner_not_written`).
#[derive(Clone, Copy, Debug)]
struct Arrangement {
    n: usize,
    master: u32,
    links: u32,
    values: u32,
    stops: u32,
    early: u32,
    tabs: u32,
}

impl Arrangement {
    fn linked(&self, by: usize, i: usize) -> bool {
        self.links & (1 << (4 * by + i)) != 0
    }

    fn recorders(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        (0..i).filter(move |&by| self.linked(by, i))
    }

    fn records(&self, by: usize) -> impl Iterator<Item = usize> + '_ {
        (by + 1..self.n).filter(move |&i| self.linked(by, i))
    }

    fn writes(&self, i: usize) -> bool {
        self.values & (1 << i) != 0
    }

    fn tab(&self, i: usize) -> bool {
        self.tabs & (1 << i) != 0
    }

    /// The files that record `i`: none for a tab.
    fn recording(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        self.recorders(i).filter(move |_| !self.tab(i))
    }

    /// The files `by` records: none open in a tab.
    fn recorded(&self, by: usize) -> impl Iterator<Item = usize> + '_ {
        self.records(by).filter(|&i| !self.tab(i))
    }

    /// A file on disk that a tab records.
    fn below_tab(&self, i: usize) -> bool {
        !self.tab(i) && self.recorders(i).any(|by| self.tab(by))
    }

    /// Stopped by a reason of its own, or below a tab.
    fn stopped(&self, i: usize) -> bool {
        self.stops & (1 << i) != 0 || self.below_tab(i)
    }

    /// Every file is reached from the master.
    fn reached(&self) -> bool {
        (0..self.n).all(|i| self.master & (1 << i) != 0 || self.recorders(i).next().is_some())
    }

    fn facts(&self) -> Vec<FileFacts> {
        (0..self.n)
            .map(|i| {
                let ask = || match self.writes(i) {
                    true => BTreeMap::from([("h".to_string(), "9 mm".to_string())]),
                    false => BTreeMap::new(),
                };
                let placement = |owner: Option<usize>, component: u64| PlacementFacts {
                    component,
                    name: format!("P{component}"),
                    owner: owner.map(|o| format!("f{o}.sc")),
                    as_read: Some(true),
                    records: true,
                    asked: ask(),
                    ..PlacementFacts::default()
                };
                let mut placements: Vec<_> = (self.master & (1 << i) != 0).then(|| placement(None, i as u64)).into_iter().collect();
                placements.extend(self.recorders(i).map(|by| placement(Some(by), (10 * by + i) as u64)));
                let mut f = FileFacts {
                    path: format!("f{i}.sc"),
                    placements,
                    tab: self.tab(i),
                    chosen: true,
                    own: BTreeMap::from([("h".to_string(), "5 mm".to_string())]),
                    writable: ["h".to_string()].into(),
                    ..FileFacts::default()
                };
                if self.stops & (1 << i) != 0 {
                    match self.early & (1 << i) != 0 {
                        true => f.signed = true,
                        false => f.chosen = false,
                    }
                }
                if self.writes(i) && !f.signed && f.chosen {
                    f.prepared = Some(Prepared { fails: None, evaluated: BTreeMap::from([("h".to_string(), "9 mm".to_string())]) });
                }
                f
            })
            .collect()
    }

    /// The largest set of files, found by trying every subset, in which each file has no reason of its own (except those `freed`), has
    /// something to write (a value, or a file it records in the set), and has every file that records it in the set.
    fn largest(&self, freed: u32) -> u32 {
        let stopped = |i: usize| self.stopped(i) && freed & (1 << i) == 0;
        let meets = |set: u32| {
            (0..self.n).filter(|i| set & (1 << i) != 0).all(|i| {
                !stopped(i) && (self.writes(i) || self.recorded(i).any(|c| set & (1 << c) != 0)) && self.recording(i).all(|r| set & (1 << r) != 0)
            })
        };
        (0..1u32 << self.n).filter(|&set| meets(set)).max_by_key(|set| set.count_ones()).unwrap_or(0)
    }

    /// Whether file `i` is left out because a file that records it is stopped: with every file above it and its own later reasons set
    /// aside, it would be written. Only a reason later than `owner_not_written` is set aside on `i` itself.
    fn by_owner(&self, i: usize) -> bool {
        let set = self.largest(0);
        let early = self.stops & self.early & (1 << i) != 0 || self.below_tab(i);
        let blocked = |r: usize| self.stopped(r) || self.by_owner(r);
        let mut above = 0u32;
        let mut todo = vec![i];
        while let Some(at) = todo.pop() {
            for r in self.recording(at) {
                above |= 1 << r;
                todo.push(r);
            }
        }
        set & (1 << i) == 0 && !early && self.recording(i).any(blocked) && self.largest(above | (1 << i)) & (1 << i) != 0
    }

    /// Each file's row, as the rule has it: written in the set; else its reason before `owner_not_written`, else that, else its later
    /// reason; else unchanged. A file a link passes no value to has a row only when it records a file with one.
    fn expected(&self) -> Vec<(String, WriteState, Option<WriteReason>)> {
        let set = self.largest(0);
        let mut row = self.values;
        for _ in 0..self.n {
            row |= (0..self.n).filter(|&i| self.recorded(i).any(|c| row & (1 << c) != 0)).fold(0, |r, i| r | (1 << i));
        }
        (0..self.n)
            .filter(|i| row & (1 << i) != 0)
            .map(|i| {
                let stop = (self.stops & (1 << i) != 0).then_some(self.early & (1 << i) != 0);
                let (state, reason) = match stop {
                    _ if set & (1 << i) != 0 => (WriteState::Ready, None),
                    Some(true) => (WriteState::LeftOut, Some(WriteReason::Signed)),
                    _ if self.below_tab(i) => (WriteState::LeftOut, Some(WriteReason::OwnerInTab)),
                    _ if self.by_owner(i) => (WriteState::LeftOut, Some(WriteReason::OwnerNotWritten)),
                    Some(false) => (WriteState::LeftOut, Some(WriteReason::NotChosen)),
                    None => (WriteState::Unchanged, None),
                };
                (format!("f{i}.sc"), state, reason)
            })
            .collect()
    }
}

/// The write set and each file's row, over every arrangement of up to four files below the master (each may link any later one, so
/// shared files and four levels are in), no file, each file and each two files given a reason of their own, one that comes before
/// `owner_not_written` or one that comes after it, each file with and without a value to write, and open in a tab or not (every set of
/// tabs up to three files, at most two of four). The rows are worked out here another way: the set by trying every subset. A file left
/// out because of a file that records it names a stopped one, or the tab; the reasons keep the order the issue gives.
#[test]
fn the_write_set_is_the_largest_and_each_file_says_its_first_cause() {
    use WriteReason::*;
    let order = [
        Unreadable,
        KeptBodies,
        NotAsRead,
        NamedOtherwise,
        Newer,
        Signed,
        OpenInTab,
        Configuration,
        OwnerInTab,
        OwnerNotWritten,
        Conflict,
        NotChosen,
        DoesNotRebuild,
        NotAsPassed,
        ChildNotWritten,
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "the reasons' order");
    let (mut cases, mut seen) = (0, BTreeSet::new());
    for n in 1..=4usize {
        let pairs: Vec<(usize, usize)> = (0..n).flat_map(|j| (j + 1..n).map(move |i| (j, i))).collect();
        for links in 0..1u32 << pairs.len() {
            let links = pairs.iter().enumerate().filter(|(k, _)| links & (1 << k) != 0).fold(0, |l, (_, (j, i))| l | (1 << (4 * j + i)));
            for master in 1..1u32 << n {
                let stops = (0..1u32 << n).filter(|s| s.count_ones() <= 2);
                let kinds = stops.flat_map(|stops| (0..1u32 << n).filter(move |e| e & !stops == 0).map(move |early| (stops, early)));
                let tab_sets = (0..1u32 << n).filter(|tabs| n < 4 || tabs.count_ones() <= 2);
                let kinds = kinds.flat_map(|kind| (0..1u32 << n).map(move |values| (kind, values)));
                for (((stops, early), values), tabs) in kinds.flat_map(|kind| tab_sets.clone().map(move |tabs| (kind, tabs))) {
                    let a = Arrangement { n, master, links, values, stops, early, tabs };
                    if !a.reached() {
                        continue;
                    }
                    cases += 1;
                    let rows = decide(&a.facts());
                    let got: Vec<_> = rows.iter().map(|r| (r.path.clone(), r.state, r.reason)).collect();
                    seen.extend(got.iter().map(|(_, state, reason)| format!("{state:?} {reason:?}")));
                    let mut want = a.expected();
                    want.sort_by_key(|(path, ..)| got.iter().position(|(p, ..)| p == path));
                    assert_eq!(got, want, "{a:?}");
                    for r in &rows {
                        let records: Vec<_> = r.records.iter().map(String::as_str).collect();
                        let i: usize = r.path[1..2].parse().unwrap();
                        let set = a.largest(0);
                        let expected: Vec<String> =
                            a.recorded(i).filter(|c| set & (1 << c) != 0 && r.state == WriteState::Ready).map(|c| format!("f{c}.sc")).collect();
                        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
                        assert_eq!((records, r.tab), (expected, a.tab(i)), "{a:?} {r:?}");
                        let named = r.detail.as_deref().unwrap_or_default();
                        if r.reason == Some(OwnerNotWritten) {
                            assert!(
                                a.recording(i).any(|o| named.starts_with(&format!("`f{o}.sc`, which links it, is not written: "))),
                                "{a:?} {r:?}"
                            );
                        }
                        if r.reason == Some(OwnerInTab) {
                            let tab = a.recorders(i).find(|&o| a.tab(o)).unwrap();
                            assert_eq!(named, format!("`f{tab}.sc`, which links it, is open in a tab: write values from that tab"), "{a:?}");
                        }
                    }
                    // Each file that links another comes before it.
                    let place = |i: usize| rows.iter().position(|r| r.path == format!("f{i}.sc"));
                    for (j, i) in pairs.iter().filter(|(j, i)| a.linked(*j, *i)) {
                        assert!(place(*j).zip(place(*i)).is_none_or(|(j, i)| j < i), "{a:?}");
                    }
                }
            }
        }
    }
    assert!(cases > 150_000, "{cases}");
    let outcomes = [
        "Ready None",
        "Unchanged None",
        "LeftOut Some(Signed)",
        "LeftOut Some(OwnerInTab)",
        "LeftOut Some(OwnerNotWritten)",
        "LeftOut Some(NotChosen)",
    ];
    assert_eq!(seen, outcomes.map(String::from).into(), "every outcome is met");
}

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id} {p}: {e}"))
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("solidcraft-write-values-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // As a name is written (Windows gives the canonical path its own spelling).
    PathBuf::from(crate::cmd::design_link::compared(&dir.canonicalize().unwrap()))
}

/// A box as high as its user parameter `name` (`own`), beside the parameters `more`; saved at `path`.
fn save_part(path: &Path, name: &str, own: &str, more: &[(&str, &str, &str)]) -> Session {
    let mut part = Session::default();
    for (name, expression, unit) in more {
        run(&mut part, "parameters.add", json!({"name": name, "expression": expression, "unit": unit}));
    }
    run(&mut part, "parameters.add", json!({"name": name, "expression": own}));
    run(&mut part, "solid.box", json!({"length": 10, "width": 20, "height": name, "body_name": "Box"}));
    run(&mut part, "file.save", json!({"path": path}));
    part
}

fn opened(path: &Path) -> Session {
    let mut s = Session::default();
    run(&mut s, "doc.open", json!({"path": path}));
    s
}

/// A master at `dir/master.sc` with the parameter `value` (`passed`), linking each part as its component with `h = value`.
fn master(dir: &Path, parts: &[(&Path, &str)], passed: &str) -> Session {
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "value", "expression": passed}));
    for (part, component) in parts {
        run(&mut s, "component.insert_design", json!({"path": part, "name": component, "parameter_expressions": {"h": "value"}}));
    }
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    s
}

fn link<'a>(s: &'a Session, file: &str) -> &'a solidcraft_doc::DesignLink {
    s.doc.links.values().find(|l| l.path.ends_with(file)).unwrap()
}

fn digest(path: &Path) -> String {
    super::super::digest_kept(&std::fs::read(path).unwrap())
}

fn backup(path: &Path) -> PathBuf {
    solidcraft_io::backup_path(path)
}

/// Each file and its backup, as they are on disk.
fn disk(paths: &[PathBuf]) -> Vec<[Option<Vec<u8>>; 2]> {
    paths.iter().map(|p| [std::fs::read(p).ok(), std::fs::read(backup(p)).ok()]).collect()
}

/// A dry run, which changes nothing: every linked file, the master's own and their backups, the open design, its history, its selection
/// and its records are as before, and a drive that was waiting (or a sketch finish) still is.
fn preview(s: &mut Session, mut p: Value) -> Value {
    let from = s.path.as_ref().map_or_else(std::env::temp_dir, |p| Path::new(p).parent().unwrap().to_path_buf());
    let files: Vec<PathBuf> = s.doc.links.values().map(|l| from.join(&l.path)).chain(s.path.as_ref().map(PathBuf::from)).collect();
    let state = |s: &Session| {
        let drive = (super::super::parameters::drive_waiting(s), s.links_reconciled, s.sketch_finish_pending);
        (disk(&files), s.undo.len(), s.redo.len(), s.selection.clone(), drive, s.revision, s.design_token(), s.is_dirty())
    };
    let (before, doc) = (state(s), s.doc.clone());
    p["dry_run"] = json!(true);
    let reply = run(s, "component.write_link_values", p);
    assert!(state(s) == before && Arc::ptr_eq(&doc, &s.doc), "a preview changes nothing: {reply}");
    assert_eq!(reply["committed"], false);
    reply
}

/// The write of the preview `shown`, asked for as `p` was.
fn write_shown(s: &mut Session, mut p: Value, shown: &Value) -> Value {
    p["preview"] = shown["preview"].clone();
    run(s, "component.write_link_values", p)
}

fn write(s: &mut Session, p: Value) -> Value {
    let shown = preview(s, p.clone());
    write_shown(s, p, &shown)
}

/// The plan of a preview as the window makes it: on another thread, on a copy at this design's path. It is this design's.
fn planned(s: &Session, p: &Value) -> Plan {
    let mut copy = s.scratch();
    copy.path.clone_from(&s.path);
    let (asked, caller) = (p.clone(), Caller::current());
    let (reply, plan) = std::thread::spawn(move || copy.preview_link_values(&caller, &asked, &[])).join().unwrap().unwrap();
    let plan = plan.unwrap();
    assert!(reply["preview"] == plan.token && plan.is_current(s, &[]), "made on a copy, it fits the design: {reply}");
    plan
}

/// Whether this is the process test `name` has to itself, which it is run in: an offered plan is compared with process-wide preferences,
/// which other tests change.
fn alone(name: &str) -> bool {
    const ALONE: &str = "SOLIDCRAFT_WRITE_VALUES_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let name = std::format!("{}::{name}", module_path!().split_once("::").unwrap().1);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    let out = child.args(["--exact", &name, "--nocapture"]).env(ALONE, "1").output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
    false
}

/// [`preview`] and, `offered`, its plan, offered to the write that follows.
fn shown(s: &mut Session, offered: bool) -> Value {
    let shown = preview(s, json!({}));
    if offered {
        let plan = planned(s, &json!({}));
        assert_eq!(shown["preview"], plan.token, "the dry run's token");
        s.offer_link_values(Some(plan), Vec::new());
    }
    shown
}

fn states(reply: &Value) -> Vec<&str> {
    reply["files"].as_array().unwrap().iter().map(|f| f["state"].as_str().unwrap()).collect()
}

fn row<'a>(reply: &'a Value, file: &str) -> &'a Value {
    let files = reply["files"].as_array().unwrap();
    files.iter().find(|f| f["path"].as_str().is_some_and(|p| p.ends_with(file))).unwrap_or_else(|| panic!("no {file} in {reply}"))
}

/// A file is ready only if its placements could still build it as written. A part declares `w <= h`, not enforced on its own
/// edit; one placement passes `w = 8 mm`, another `h = 5 mm`. Each builds against the file and they ask no value of each other, but the
/// file holding both is past the limit: it is left out naming the rule, and it and its backup keep their bytes. Inside the limit, written.
#[test]
fn a_file_its_placements_could_not_build_as_written_is_left_out() {
    let dir = folder("limit");
    let part = dir.join("part.sc");
    let mut p = save_part(&part, "h", "10 mm", &[("w", "3 mm", "mm")]);
    let rule = json!({"id": "limit", "name": "Width limit", "condition": {"type": "always"},
        "effect": {"type": "parameter_range", "parameter": "w", "minimum": "0 mm", "maximum": "h"}});
    run(&mut p, "config.configure", json!({"params": ["w"]}));
    run(&mut p, "config.rule", json!({"rule": rule}));
    run(&mut p, "file.save", json!({"path": part}));
    let mut s = Session::default();
    for (name, passed) in [("Wide", json!({"w": "8 mm"})), ("Low", json!({"h": "5 mm"}))] {
        run(&mut s, "component.insert_design", json!({"path": part, "name": name, "parameter_expressions": passed}));
    }
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    std::fs::copy(&part, backup(&part)).unwrap();
    let before = disk(std::slice::from_ref(&part));
    let done = write(&mut s, json!({}));
    let left = row(&done, "part.sc");
    assert!(left["state"] != "saved" && left["detail"].as_str().is_some_and(|d| d.contains("Width limit")), "{done}");
    assert_eq!(disk(std::slice::from_ref(&part)), before, "the file and its backup keep their bytes");
    run(&mut s, "component.link_parameters", json!({"component": "Wide", "set": {"w": "4 mm"}}));
    assert_eq!(row(&write(&mut s, json!({})), "part.sc")["state"], "saved");
    let written = opened(&part).doc.own_parameter_values();
    assert_eq!((written["h"].as_str(), written["w"].as_str()), ("5 mm", "4 mm"));
    let _ = std::fs::remove_dir_all(dir);
}

/// A file is checked as each placement builds it: with the values it passes, a generator's too (it asks none), and the part's rules' drives, then
/// rebuilt. Past `w <= h`: a placement asks `h = 5 mm` and a generator builds with `w = 8 mm`. A rule drives a box's depth to `h - w`:
/// one placement asks `h = 5 mm`, another `w = 5 mm`, so the box has none. Each built before; each file is left out, keeping its bytes.
/// A file a placement builds differently from how it would be written is left out too, naming the rule: that drive. A rule that
/// suppresses the only body when `h < 8 mm` and `d < 5 mm`, one placement passing `h`, another `d`, fires in the file's own edit
/// already, and a link refuses a design with no solid body: left out. In a file whose `h` is a formula the write keeps, where the
/// rule does not fire, written.
#[test]
fn a_file_is_checked_as_each_placement_builds_it() {
    let dir = folder("each-build");
    let [limited, driven, hidden, shown] = ["limited.sc", "driven.sc", "hidden.sc", "shown.sc"].map(|file| dir.join(file));
    let below = |name: &str, most: &str| json!({"type": "parameter", "parameter": name, "operator": "lt", "expression": most});
    let short = json!({"type": "all", "conditions": [below("h", "8 mm"), below("d", "5 mm")]});
    let rules = [
        ("w", json!({"type": "parameter_range", "parameter": "w", "minimum": "0 mm", "maximum": "h"}), &limited),
        ("d", json!({"type": "drive_parameter", "parameter": "d", "expression": "h - w"}), &driven),
        ("h", Value::Null, &hidden),
        ("h", Value::Null, &shown),
    ];
    for (target, effect, path) in rules {
        let own = if target == "h" { "2 * w + 4 mm" } else { "10 mm" };
        let mut p = save_part(path, "h", own, &[("w", "3 mm", "mm"), ("d", "7 mm", "mm")]);
        if target != "h" {
            run(&mut p, "solid.box", json!({"length": 10, "width": "d", "height": "h", "body_name": "Deep"}));
        }
        run(&mut p, "config.configure", json!({"params": [target]}));
        let boxed = p.doc.features.last().map(|f| f.name.clone());
        let (when, effect) = match target {
            "h" => (short.clone(), json!({"type": "drive_suppression", "feature": boxed, "value": true})),
            _ => (json!({"type": "always"}), effect),
        };
        let rule = json!({"id": "rule", "name": format!("{target} rule"), "condition": when, "effect": effect});
        run(&mut p, "config.rule", json!({"rule": rule}));
        run(&mut p, "file.save", json!({"path": path}));
    }
    let mut s = Session::default();
    let placed = [(&limited, "Low", json!({"h": "5 mm"})), (&driven, "Short", json!({"h": "5 mm"})), (&driven, "Wide", json!({"w": "5 mm"}))]
        .into_iter()
        .chain([(&hidden, "Hidden", json!({"w": "0.5 mm", "h": "5 mm"})), (&shown, "Shown", json!({"w": "2.5 mm", "h": "9 mm"}))])
        .chain([(&hidden, "Thin", json!({"d": "2 mm"})), (&shown, "Slim", json!({"d": "2 mm"}))]);
    for (part, name, passed) in placed {
        run(&mut s, "component.insert_design", json!({"path": part, "name": name, "parameter_expressions": passed}));
    }
    let code = run(&mut s, "component.insert_design", json!({"path": limited, "name": "Code"}))["component"].clone();
    run(&mut s, "component.set_link_parameters", json!({"component": "Code", "parameters": {"w": "8 mm"}}));
    run(&mut s, "component.metadata.set", json!({"component": code, "values": {"org.solidcraft.generator": {"id": "rail"}}}));
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    let before = disk(&[limited.clone(), driven.clone(), hidden.clone()]);
    let done = write(&mut s, json!({}));
    let differently = "a placement builds it differently from how it would be written: rule";
    for (file, says) in
        [("limited.sc", "w rule".to_string()), ("driven.sc", format!("{differently} `d rule`")), ("hidden.sc", "no solid bodies to link".into())]
    {
        assert!(row(&done, file)["detail"].as_str().is_some_and(|d| d.contains(&says)), "{done}");
    }
    assert_eq!(states(&done), ["left_out", "left_out", "left_out", "saved"], "a rule that does not fire leaves the file writable");
    assert_eq!(disk(&[limited, driven, hidden]), before, "the files keep their bytes");
    assert_eq!(opened(&shown).doc.param("h").map(|p| p.expr.as_str()), Some("2 * w + 4 mm"), "the formula kept");
    let _ = std::fs::remove_dir_all(dir);
}

/// A value a placement asks within `NotAsPassed`'s 1e-9 of the file's is not written, so each placement's
/// values are checked as the model evaluates them, to a relative 1e-12. A height that turns half a unit of `k` into 10 mm: left out. A
/// file that holds `7.62 mm`, asked `0.3 in` beside another value: written.
#[test]
fn a_value_asked_near_the_one_in_the_file_is_checked_as_asked() {
    let dir = folder("near");
    let [far, inches] = ["far.sc", "inches.sc"].map(|file| dir.join(file));
    let mut p = Session::default();
    for (name, value, unit) in [("a", "30 mm", "mm"), ("k", "1000000000", "none")] {
        run(&mut p, "parameters.add", json!({"name": name, "expression": value, "unit": unit}));
    }
    run(&mut p, "solid.box", json!({"length": 10, "width": 10, "height": "a - (k - 1000000000) * 20 mm", "body_name": "Tall"}));
    run(&mut p, "file.save", json!({"path": far}));
    save_part(&inches, "h", "7.62 mm", &[("w", "3 mm", "mm")]);
    let mut s = Session::default();
    let placed =
        [(&far, "Odd", json!({"k": "1000000000.5"})), (&far, "Low", json!({"a": "10 mm"})), (&inches, "Inch", json!({"h": "0.3 in", "w": "4 mm"}))];
    for (part, name, passed) in placed {
        run(&mut s, "component.insert_design", json!({"path": part, "name": name, "parameter_expressions": passed}));
    }
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    let before = disk(std::slice::from_ref(&far));
    let done = write(&mut s, json!({}));
    assert!(row(&done, "far.sc")["detail"].as_str().is_some_and(|d| d.ends_with("`k` is other than it would be written")), "{done}");
    assert_eq!((states(&done), disk(std::slice::from_ref(&far))), (vec!["left_out", "saved"], before), "{done}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A file is written only if it builds opened fresh from its bytes. The cases, the text in the file (a link
/// passes numbers): a sketch Caption reads `Label`, of `gauge` measured later, or thrice a text of 128 reads (256 at most). Placements ask
/// `mode = 1` and `k = 1`, each building it with Caption suppressed; written with both, Caption fails already as the file is prepared.
#[test]
fn a_file_is_written_only_if_it_builds_when_opened_fresh() {
    let dir = folder("fresh");
    let [early, many] = ["early.sc", "many.sc"].map(|file| dir.join(file));
    for (path, words, label) in [(&early, "Label", "number(gauge, 0)"), (&many, "Label + Label + Label", "t7 + '-'")] {
        let mut p = save_part(path, "h", "10 mm", &[("mode", "0", "none"), ("k", "0", "none"), ("Label", "10", "text"), ("t0", "x", "text")]);
        for k in 1..8 {
            run(&mut p, "parameters.add", json!({"name": format!("t{k}"), "expression": format!("t{0} + '-' + t{0}", k - 1), "unit": "text"}));
        }
        run(&mut p, "sketch.create", json!({"plane": "XY", "name": "Caption"}));
        run(&mut p, "sketch.text", json!({"at": [1, 5], "height": 8, "text_expression": words}));
        run(&mut p, "sketch.finish", json!({}));
        run(&mut p, "sketch.create", json!({"plane": "XY"}));
        run(&mut p, "sketch.line", json!({"points": [[0, 0], [10, 0]]}));
        run(&mut p, "sketch.dimension", json!({"entities": ["l1"], "driven": true, "name": "gauge"}));
        run(&mut p, "sketch.finish", json!({}));
        run(&mut p, "config.configure", json!({"params": ["mode", "k"]}));
        let off = |name: &str| json!({"type": "parameter", "parameter": name, "operator": "lt", "expression": "0.5"});
        let when = json!({"type": "any", "conditions": [off("mode"), off("k")]});
        let effect = json!({"type": "drive_suppression", "feature": "Caption", "value": true});
        run(&mut p, "config.rule", json!({"rule": {"id": "rule", "name": "Caption rule", "condition": when, "effect": effect}}));
        run(&mut p, "parameters.change", json!({"name": "Label", "expression": label}));
        run(&mut p, "file.save", json!({"path": path}));
    }
    let mut s = Session::default();
    for (path, name, asked) in [(&early, "Early", "mode"), (&early, "Early k", "k"), (&many, "Many", "mode"), (&many, "Many k", "k")] {
        run(&mut s, "component.insert_design", json!({"path": path, "name": name, "parameter_expressions": {asked: "1"}}));
    }
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    let before = disk(&[early.clone(), many.clone()]);
    let done = write(&mut s, json!({}));
    for (file, says) in [("early.sc", "`gauge` has no value"), ("many.sc", "read each other more than 256 times")] {
        assert!(row(&done, file)["detail"].as_str().is_some_and(|d| d.starts_with("feature Caption fails") && d.ends_with(says)), "{done}");
    }
    assert_eq!((states(&done), disk(&[early, many])), (vec!["left_out", "left_out"], before), "{done}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A generator's numbers are an ordering code's, so its placement asks nothing. A file only a generator's placement links gets
/// no row, and beside a placement that passes a value it makes no conflict; but it builds that file with its own numbers, not as written,
/// so the file is left out.
#[test]
fn a_generators_placement_asks_nothing() {
    let dir = folder("generator");
    let [door, rail] = ["door.sc", "rail.sc"].map(|file| dir.join(file));
    save_part(&door, "h", "1 mm", &[]);
    save_part(&rail, "h", "1 mm", &[]);
    let mut s = master(&dir, &[(&door, "Door")], "40 mm");
    for (file, name) in [(&door, "Door code"), (&rail, "Rail code")] {
        let comp = run(&mut s, "component.insert_design", json!({"path": file, "name": name}))["component"].as_u64().unwrap();
        run(&mut s, "component.set_link_parameters", json!({"component": name, "parameters": {"h": "9 mm"}}));
        run(&mut s, "component.metadata.set", json!({"component": comp, "values": {"org.solidcraft.generator": {"id": "rail"}}}));
    }
    let shown = preview(&mut s, json!({}));
    assert!(shown["files"].as_array().unwrap().iter().all(|f| !f["path"].as_str().unwrap().ends_with("rail.sc")), "{shown}");
    assert_eq!(states(&shown), ["left_out"]);
    assert!(row(&shown, "door.sc")["detail"].as_str().is_some_and(|d| d.ends_with("a generator's placement passes it other values")), "{shown}");
    // Its placement inside an owner file: the file is left out, and the owner, which would only have recorded it, is not saved and keeps
    // its bytes and its backup.
    let owner = dir.join("owner.sc");
    let mut o = Session::default();
    let comp = run(&mut o, "component.insert_design", json!({"path": door, "name": "Door code"}))["component"].clone();
    run(&mut o, "component.set_link_parameters", json!({"component": "Door code", "parameters": {"h": "9 mm"}}));
    run(&mut o, "component.metadata.set", json!({"component": comp, "values": {"org.solidcraft.generator": {"id": "rail"}}}));
    run(&mut o, "file.save", json!({"path": owner}));
    std::fs::copy(&owner, backup(&owner)).unwrap();
    let mut s = master(&dir, &[(&door, "Door")], "40 mm");
    run(&mut s, "component.insert_design", json!({"path": owner, "name": "Owner"}));
    let before = disk(&[door.clone(), owner.clone()]);
    let done = write(&mut s, json!({}));
    assert_eq!((&row(&done, "door.sc")["state"], disk(&[door, owner])), (&json!("left_out"), before), "{done}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A file saved only to record a written child is checked as its placements build it too. `owner.sc` holds
/// 1 mm and links `child.sc`, which the master writes; a generator's placement in `holder.sc` builds the owner at 9 mm. The owner is
/// left out, so the child is not written either, and the three keep their bytes and their backups.
#[test]
fn a_file_saved_only_to_record_a_child_is_checked_as_its_placements_build_it() {
    let dir = folder("record-only");
    let files = ["child.sc", "owner.sc", "holder.sc"].map(|file| dir.join(file));
    let [child, owner, holder] = files.clone();
    save_part(&child, "h", "1 mm", &[]);
    let mut o = save_part(&owner, "h", "1 mm", &[]);
    run(&mut o, "component.insert_design", json!({"path": child, "name": "Child"}));
    run(&mut o, "file.save", json!({"path": owner, "linked_bodies": true}));
    let mut h = Session::default();
    let comp = run(&mut h, "component.insert_design", json!({"path": owner, "name": "Owner code"}))["component"].clone();
    run(&mut h, "component.set_link_parameters", json!({"component": "Owner code", "parameters": {"h": "9 mm"}}));
    run(&mut h, "component.metadata.set", json!({"component": comp, "values": {"org.solidcraft.generator": {"id": "rail"}}}));
    run(&mut h, "file.save", json!({"path": holder, "linked_bodies": true}));
    let mut s = master(&dir, &[(&child, "Child")], "40 mm");
    run(&mut s, "component.insert_design", json!({"path": holder, "name": "Holder"}));
    files.iter().for_each(|f| _ = std::fs::copy(f, backup(f)).unwrap());
    let before = disk(&files);
    let done = write(&mut s, json!({}));
    assert!(row(&done, "owner.sc")["detail"].as_str().is_some_and(|d| d.contains("a generator's placement passes it other values")), "{done}");
    assert_eq!((&row(&done, "child.sc")["state"], disk(&files)), (&json!("left_out"), before), "{done}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A file Write Values replaced is never built from the copy a link kept open of it. A value edit keeps the part open, built
/// from its old `w`; the write then gives the file the `w` passed. The link stops passing `w`: the next value edit's bodies have the
/// written `w`, not the kept copy's.
#[test]
fn a_written_file_is_not_built_from_the_copy_kept_open() {
    let dir = folder("kept-open");
    let part = dir.join("block.sc");
    let mut block = Session::default();
    run(&mut block, "parameters.add", json!({"name": "h", "expression": "5 mm"}));
    run(&mut block, "parameters.add", json!({"name": "w", "expression": "20 mm"}));
    run(&mut block, "solid.box", json!({"length": 10, "width": "w", "height": "h", "body_name": "Block"}));
    run(&mut block, "file.save", json!({"path": part}));
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "lift", "expression": "12 mm"}));
    run(&mut s, "parameters.add", json!({"name": "wide", "expression": "30 mm"}));
    run(&mut s, "component.insert_design", json!({"path": part, "name": "Block", "parameter_expressions": {"h": "lift", "w": "wide"}}));
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    run(&mut s, "parameters.change", json!({"name": "lift", "expression": "7 mm"}));
    let volume = |s: &mut Session| run(s, "inspect.measure", json!({}))["total"]["volume_mm3"].as_f64().unwrap_or(f64::NAN);
    assert!((volume(&mut s) - 10.0 * 30.0 * 7.0).abs() < 1e-6);
    assert_eq!(row(&write(&mut s, json!({})), "block.sc")["state"], "saved");
    run(&mut s, "component.link_parameters", json!({"component": "Block", "set": {"w": null}}));
    let passes = &link(&s, "block.sc").parameters;
    assert!(!passes.contains_key("w") && !link(&s, "block.sc").parameter_expressions.contains_key("w"), "{passes:?}");
    run(&mut s, "parameters.change", json!({"name": "lift", "expression": "9 mm"}));
    assert!((volume(&mut s) - 10.0 * 30.0 * 9.0).abs() < 1e-6, "the written w, not the kept copy's 20 mm: {}", volume(&mut s));
    assert_eq!(link(&s, "block.sc").file_sha256.as_deref(), Some(digest(&part).as_str()));
    let _ = std::fs::remove_dir_all(dir);
}

/// The door: the master passes a height; after the write the door's file opens on its own at that value, the mark is gone, and the next
/// value edit in the master drives the part with no "file changed". Prepared twice it is the same document; a write that would save
/// another one than its preview's writes nothing.
#[test]
fn the_door_opens_on_its_own_at_the_passed_value_and_the_mark_goes() {
    let dir = folder("door");
    let door = dir.join("door.sc");
    save_part(&door, "h", "1 mm", &[]);
    std::fs::copy(&door, backup(&door)).unwrap();
    let mut s = master(&dir, &[(&door, "Door")], "40 mm");
    assert_eq!(run(&mut s, "component.links", json!({}))["links"][0]["differs"][0]["passed"], "40 mm");
    // Neither the preview nor recording the write rebuilds this design: a sketch finish still to be shown stays so.
    s.sketch_finish_pending = true;
    let shown = preview(&mut s, json!({}));
    assert_eq!((states(&shown), &shown["files"][0]["changes"]), (vec!["ready"], &json!([{"name": "h", "old": "1 mm", "new": "40 mm"}])));
    assert_eq!(preview(&mut s, json!({}))["preview"], shown["preview"], "the same document, prepared twice");
    let before = disk(std::slice::from_ref(&door));
    let files = write_shown(&mut s, json!({"files": [door]}), &shown);
    assert_eq!((&files["committed"], &files["files"]), (&json!(false), &shown["files"]), "another request, with the same rows");
    super::ALTER_PREPARED.with(|a| a.set(true));
    let other = write_shown(&mut s, json!({}), &shown);
    super::ALTER_PREPARED.with(|a| a.set(false));
    assert_eq!((&other["committed"], disk(std::slice::from_ref(&door))), (&json!(false), before.clone()), "{other}");
    let done = write_shown(&mut s, json!({}), &shown);
    assert_eq!((&done["committed"], states(&done), s.sketch_finish_pending), (&json!(true), vec!["saved"], true), "{done}");
    assert_eq!(std::fs::read(backup(&door)).ok(), before[0][0], "the version replaced is kept");
    assert_eq!(opened(&door).doc.own_parameter_values().get("h").map(String::as_str), Some("40 mm"));
    let listed = run(&mut s, "component.links", json!({}));
    assert!(listed["links"][0].get("differs").is_none_or(|d| d.as_array().is_some_and(Vec::is_empty)), "{listed}");
    assert_eq!(listed["links"][0]["changed"], false, "{listed}");
    let changed = run(&mut s, "parameters.change", json!({"name": "value", "expression": "30 mm"}));
    assert!(changed["linked"] == json!(["Door"]) && changed.get("link_warnings").is_none(), "{changed}");
    let _ = std::fs::remove_dir_all(dir);
}

/// What was prepared is written only where it still fits: not when the design, its version, its file or the tabs are others by then, and
/// never from a copy.
#[test]
fn a_prepared_write_is_not_made_in_a_design_or_beside_tabs_it_was_not_prepared_for() {
    let dir = folder("fits");
    let door = dir.join("door.sc");
    save_part(&door, "h", "5 mm", &[]);
    let mut s = master(&dir, &[(&door, "Door")], "7 mm");
    let request = Request::read(&s, &json!({}), true).unwrap();
    let before = disk(std::slice::from_ref(&door));
    let changes: [&dyn Fn(&mut Session); 5] = [
        &|s| s.doc_mut().name.push('2'),
        &|s| drop(run(s, "parameters.add", json!({"name": "other", "expression": "1 mm"}))),
        &|s| s.open_designs.set([door.display().to_string()]),
        &|s| s.path = None,
        &|s| {
            let (doc, token) = (s.doc.clone(), s.design_token());
            let at = run(s, "edit.checkpoint", json!({}))["checkpoint"].clone();
            run(s, "edit.restore_checkpoint", json!({"checkpoint": at}));
            assert!(Arc::ptr_eq(&doc, &s.doc) && token != s.design_token(), "the same document, another version of it");
        },
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let path = s.path.clone();
        let plan = prepare(&s, &request).unwrap();
        let token = plan.token.clone();
        change(&mut s);
        assert!(publish(&mut s, plan, &token, &[]).unwrap().unwrap().is_err(), "{n}");
        assert_eq!(disk(std::slice::from_ref(&door)), before, "{n}");
        s.open_designs.set([]);
        s.path = path;
    }
    let shown = preview(&mut s, json!({}));
    let copied = s.scratch().execute("component.write_link_values", &json!({"preview": shown["preview"]})).unwrap_err().to_string();
    let mut copy = s.scratch();
    let plan = prepare(&s, &request).unwrap();
    let token = plan.token.clone();
    copy.replace_design(Session::default());
    assert!(publish(&mut copy, plan, &token, &[]).is_err_and(|e| copied.contains("not from a copy") && e.to_string() == copied), "{copied}");
    assert_eq!(disk(std::slice::from_ref(&door)), before);
    // The file changed on disk since it was prepared: its save says so, and it is left alone.
    let was = std::fs::read(&door).unwrap();
    let plan = prepare(&s, &request).unwrap();
    let token = plan.token.clone();
    std::fs::write(&door, b"another program's").unwrap();
    let rows = publish(&mut s, plan, &token, &[]).unwrap().unwrap().unwrap_or_else(|_| panic!("it fits"));
    assert_eq!((rows[0].state, std::fs::read(&door).unwrap()), (WriteState::Failed, b"another program's".to_vec()));
    std::fs::write(&door, &was).unwrap();
    assert_eq!(states(&write(&mut s, json!({}))), ["saved"]);
    let _ = std::fs::remove_dir_all(dir);
}

/// Each kind of value a link passes: the file's own, the same in another unit, and another value.
const KINDS: [(&str, &str, &str); 6] = [
    ("5 mm", "0.5 cm", "8 mm"),
    ("30 deg", "0.5235987755982988 rad", "45 deg"),
    ("3", "3", "4"),
    ("2 kg", "2000 g", "3 kg"),
    ("5 cm³", "5 ml", "6 ml"),
    ("3 cm²", "300 mm²", "4 cm²"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Made {
    Ready,
    Unchanged,
    /// Left out before anything is prepared: its link has no record of what it read.
    Stopped,
}

/// Files `a.sc`, `b.sc`, … each with a parameter `q` of kind `kinds[i]`, and a master linking each, passing the same value in another unit
/// (unchanged) or another value (ready, or stopped by a link with no record). Each file has an old backup already. With an odd `kind` each
/// also links `under.sc`, passing it `q` when `q` is a length, else nothing.
fn files(dir: &Path, made: &[Made], kind: usize) -> (Session, Vec<PathBuf>) {
    let mut paths = Vec::new();
    let mut s = Session::default();
    let under = (kind % 2 == 1).then(|| dir.join("under.sc"));
    if let Some(under) = &under {
        save_part(under, "h", "5 mm", &[]);
    }
    for (i, m) in made.iter().enumerate() {
        let (own, same, other) = KINDS[(kind + i) % KINDS.len()];
        let path = dir.join(format!("{}.sc", (b'a' + i as u8) as char));
        let mut part = Session::default();
        run(&mut part, "parameters.add", json!({"name": "q", "expression": own}));
        run(&mut part, "solid.box", json!({"length": 10, "width": 20, "height": 5, "body_name": "Box"}));
        if let Some(under) = &under {
            let passed = if own.ends_with(" mm") { json!({"h": "q"}) } else { json!({}) };
            run(&mut part, "component.insert_design", json!({"path": under, "name": "Under", "parameter_expressions": passed}));
        }
        run(&mut part, "file.save", json!({"path": path}));
        std::fs::copy(&path, backup(&path)).unwrap();
        let passed = if *m == Made::Unchanged { same } else { other };
        let name = format!("P{i}");
        run(&mut s, "component.insert_design", json!({"path": path, "name": name, "parameter_expressions": {"q": passed}}));
        if *m == Made::Stopped {
            let comp = *s.doc.links.iter().find(|(_, l)| Path::new(&l.path) == path).unwrap().0;
            s.doc_mut().links.get_mut(&comp).unwrap().file_sha256 = None;
        }
        paths.push(path);
    }
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    (s, paths)
}

/// `case` run on the files of `plan` without and with an offered plan, each time from the same files: both give the same replies, the same
/// designs in the files, the same backups and the same link records.
fn both_ways(dir: &Path, plan: &[Made], kind: usize, case: &dyn Fn(&mut Session, &[PathBuf], bool) -> Value) {
    let (_, paths) = files(dir, plan, kind);
    let fixture: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).map(|p| (std::fs::read(&p).unwrap(), p)).collect();
    let before = opened(&dir.join("master.sc")).doc.links.clone();
    let run = |offered: bool| {
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::create_dir_all(dir).unwrap();
        for (bytes, path) in &fixture {
            std::fs::write(path, bytes).unwrap();
        }
        let mut s = opened(&dir.join("master.sc"));
        // Each opening of a file gives its design a token of its own, which the preview's binds.
        (s.document_id, s.design_revision) = ("the same design".into(), "as opened".into());
        let done = case(&mut s, &paths, offered);
        assert!(s.offered_link_values.is_none(), "nothing stays offered");
        let mut records = s.doc.links.clone();
        let rows = |done: &Value| done["files"].as_array().cloned().unwrap_or_default().into_iter();
        let saved_here = |path: &Path| rows(&done).any(|row| row["state"] == "saved" && row["path"].as_str().is_some_and(|p| Path::new(p) == path));
        // Both digests of a placement whose file this run saved are of the bytes on the disk, which are this run's own; every other
        // placement's record is the one it had before, whatever happened to the other files.
        for (key, record) in records.iter_mut() {
            match paths.iter().find(|p| Path::new(&record.path).file_name() == p.file_name()).filter(|p| saved_here(p)) {
                Some(path) => {
                    let ours = |field: &mut Option<String>| field.replace("this run's".into());
                    let read = Some(digest(path));
                    assert_eq!((ours(&mut record.file_sha256), ours(&mut record.parameter_source_sha256)), (read.clone(), read), "{done}");
                }
                None => assert_eq!(Some(&*record), before.get(key), "an unwritten placement's record is as it was: {done}"),
            }
        }
        let mut saved = Vec::new();
        for (path, [file, backup]) in paths.iter().zip(disk(&paths)) {
            let read = file.as_ref().unwrap();
            // The bytes hold how long each feature took to rebuild.
            let design = super::content(read, true).unwrap_or_else(|_| digest(path));
            saved.push((design, backup, file.as_ref() == fixture.iter().find_map(|(b, p)| (p == path).then_some(b))));
        }
        (done, saved, records)
    };
    let [without, with] = [false, true].map(run);
    assert_eq!(without.0, with.0, "{plan:?}: the same reply");
    assert_eq!((without.1, without.2), (with.1, with.2), "{plan:?}: the same files, backups and records: {}", with.0);
}

/// Real files, one to three: with a matching preview each ends as previewed; one changed after the preview gets nothing written to any
/// file; one whose save fails is `failed` and the others are saved; Cancel as publishing starts writes nothing and says so; Cancel at each
/// file leaves it and the rest unwritten, with the model as it was. Checked by the files and their backups, each without and with an
/// offered plan.
#[test]
fn writing_real_files_ends_each_as_previewed_failed_or_cancelled_and_nothing_on_a_stale_preview() {
    if !alone("writing_real_files_ends_each_as_previewed_failed_or_cancelled_and_nothing_on_a_stale_preview") {
        return;
    }
    use solidcraft_doc::progress::{Progress, watch};
    let plans: [&[Made]; 4] = [
        &[Made::Ready],
        &[Made::Ready, Made::Unchanged, Made::Stopped],
        &[Made::Stopped, Made::Ready, Made::Ready],
        &[Made::Unchanged, Made::Ready, Made::Ready],
    ];
    for (n, plan) in plans.iter().enumerate() {
        let expect = |m: &Made, ready: &'static str| match m {
            Made::Ready => ready,
            Made::Unchanged => "unchanged",
            Made::Stopped => "left_out",
        };
        let ready: Vec<usize> = (0..plan.len()).filter(|&i| plan[i] == Made::Ready).collect();
        let all = |state: &'static str| plan.iter().map(|m| expect(m, state)).collect::<Vec<_>>();
        both_ways(&folder(&format!("gen-{n}")), plan, n, &|s, paths, offered| {
            let before = disk(paths);
            let under = paths[0].with_file_name("under.sc");
            let below = std::fs::read(&under).ok();
            let seen = shown(s, offered);
            assert_eq!(states(&seen), all("ready"), "{seen}");
            let done = write_shown(s, json!({}), &seen);
            for &i in &ready {
                let name = paths[i].file_name().unwrap().to_str().unwrap();
                assert_eq!(link(s, name).file_sha256, Some(digest(&paths[i])), "recorded");
            }
            assert_eq!(states(&done), all("saved"), "{done}");
            assert_eq!(std::fs::read(&under).ok(), below, "{plan:?}: the file below is untouched");
            for (i, ([bytes, bak], was)) in disk(paths).into_iter().zip(&before).enumerate() {
                match ready.contains(&i) {
                    true => assert!(bytes != was[0] && bak == was[0], "{plan:?} {i}: written, its previous version the backup"),
                    false => assert_eq!([bytes, bak], *was, "{plan:?} {i}: untouched"),
                }
            }
            done
        });
        // Each file changed on disk after the preview: nothing is written to any.
        for t in 0..plan.len() {
            both_ways(&folder(&format!("gen-{n}-stale-{t}")), plan, n, &|s, paths, offered| {
                let seen = shown(s, offered);
                std::fs::write(&paths[t], [std::fs::read(&paths[t]).unwrap(), b" ".to_vec()].concat()).unwrap();
                let before = disk(paths);
                let done = write_shown(s, json!({}), &seen);
                assert_eq!((&done["committed"], disk(paths)), (&json!(false), before), "{plan:?} {t}: nothing written");
                assert_eq!(done["preview"], preview(s, json!({}))["preview"], "the new preview");
                done
            });
        }
        // Each ready file's save fails: it fails alone.
        for &t in &ready {
            both_ways(&folder(&format!("gen-{n}-fail-{t}")), plan, n, &|s, paths, offered| {
                super::FAIL_SAVE.with(|f| *f.borrow_mut() = Some(paths[t].file_name().unwrap().to_string_lossy().into_owned()));
                let before = disk(paths);
                let seen = shown(s, offered);
                let done = write_shown(s, json!({}), &seen);
                super::FAIL_SAVE.with(|f| f.take());
                let expected: Vec<_> = plan.iter().enumerate().map(|(i, m)| if i == t { "failed" } else { expect(m, "saved") }).collect();
                assert_eq!(states(&done), expected, "{done}");
                assert!((0..plan.len()).all(|i| (disk(paths)[i] == before[i]) == (i == t || plan[i] != Made::Ready)), "{plan:?} {t}");
                done
            });
        }
        // Cancel as publishing starts: nothing is written, and the reply says so.
        both_ways(&folder(&format!("gen-{n}-start")), plan, n, &|s, paths, offered| {
            let seen = shown(s, offered);
            let (before, doc, steps) = (disk(paths), s.doc.clone(), s.undo.len());
            super::CANCEL_AT.with(|c| c.set(Some(0)));
            let done = watch(Arc::new(Progress::default()), || write_shown(s, json!({}), &seen));
            super::CANCEL_AT.with(|c| c.set(None));
            assert_eq!((&done["committed"], &done["files"], &done["preview"]), (&json!(false), &json!([]), &Value::Null), "{done}");
            assert_eq!(done["reason"], "cancelled before anything was written");
            assert!(disk(paths) == before && Arc::ptr_eq(&doc, &s.doc) && s.undo.len() == steps, "{plan:?}");
            done
        });
        // Cancel as the walk reaches each ready file: those before it are saved, it and the rest are cancelled and unwritten. The first is
        // stopped by its own save, as any save is.
        for (k, &at) in ready.iter().enumerate() {
            both_ways(&folder(&format!("gen-{n}-cancel-{k}")), plan, n, &|s, paths, offered| {
                let seen = shown(s, offered);
                let (before, model) = (disk(paths), s.model.state());
                super::CANCEL_AT.with(|c| c.set(Some(at + 1)));
                let done = watch(Arc::new(Progress::default()), || write_shown(s, json!({}), &seen));
                super::CANCEL_AT.with(|c| c.set(None));
                assert_eq!(done["committed"], true, "{done}");
                assert!(Arc::ptr_eq(&model, &s.model.state()), "recording a read evaluates nothing");
                for &i in &ready {
                    assert_eq!(states(&done)[i], if i < at { "saved" } else { "cancelled" }, "{plan:?} {k}: {done}");
                    assert_eq!(disk(paths)[i] == before[i], i >= at, "{plan:?} {k} {i}");
                    let name = paths[i].file_name().unwrap().to_str().unwrap();
                    assert_eq!(link(s, name).file_sha256, Some(digest(&paths[i])), "recorded");
                }
                done
            });
        }
    }
}

/// An offered plan is used by the write of its own preview while all it was worked out from is as it was, and only then; it is gone
/// after any call, and a copy or another design in this one's place has none. A second prepare comes out other than the preview's here,
/// so a write that is carried out used the plan.
#[test]
fn an_offered_plan_is_used_only_while_all_it_was_worked_out_from_is_as_it_was() {
    if !alone("an_offered_plan_is_used_only_while_all_it_was_worked_out_from_is_as_it_was") {
        return;
    }
    let dir = folder("offered");
    let (_, paths) = files(&dir, &[Made::Ready, Made::Unchanged, Made::Stopped], 0);
    let (master, before) = (dir.join("master.sc"), disk(&paths));
    let call = |s: &mut Session, plan: Plan, p: Value| {
        s.offer_link_values(Some(plan), Vec::new());
        super::ALTER_PREPARED.with(|a| a.set(true));
        let done = s.execute("component.write_link_values", &p);
        super::ALTER_PREPARED.with(|a| a.set(false));
        assert!(s.offered_link_values.is_none(), "{p}: nothing stays offered");
        done
    };
    let mut s = opened(&master);
    let plan = planned(&s, &json!({}));
    let token = json!({"preview": plan.token});
    let done = call(&mut s, plan, token).unwrap();
    assert_eq!((&done["committed"], states(&done)), (&json!(true), vec!["saved", "unchanged", "left_out"]), "the plan is used");
    for (path, [file, bak]) in paths.iter().zip(&before) {
        std::fs::write(path, file.as_ref().unwrap()).unwrap();
        std::fs::write(backup(path), bak.as_ref().unwrap()).unwrap();
    }
    let aged = |path: &Path, seconds: u64| {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
    };
    type Change<'a> = &'a dyn Fn(&mut Session);
    let gone = dir.join("gone");
    use solidcraft_io::limits::{self as files, FileLimits};
    use solidcraft_sketch::limits as sketches;
    let state: [(&str, Change); 14] = [
        ("an edit", &|s| drop(run(s, "parameters.add", json!({"name": "other", "expression": "1 mm"})))),
        ("an edit and its undo", &|s| {
            run(s, "parameters.add", json!({"name": "other", "expression": "1 mm"}));
            run(s, "edit.undo", json!({}));
        }),
        ("a tab", &|s| s.open_designs.set(["another.sc".to_owned()])),
        ("the path", &|s| s.path = Some(dir.join("other.sc").display().to_string())),
        ("no path", &|s| s.path = None),
        ("how results are checked", &|s| s.set_validation(solidcraft_kernel::Validation::Off)),
        ("the largest design file", &|_| files::set_preferred(FileLimits { design: files::GB, ..FileLimits::DEFAULT }).unwrap()),
        ("the largest STEP file", &|_| files::set_preferred(FileLimits { step: files::GB, ..FileLimits::DEFAULT }).unwrap()),
        ("the largest sketch", &|_| sketches::set_max_points(sketches::DEFAULT_POINTS + 1).unwrap()),
        ("whether parts are healed", &|_| solidcraft_kernel::set_heals_tolerance_defects(false)),
        ("a file that is written", &|_| aged(&paths[0], 1)),
        ("a file that agrees", &|_| aged(&paths[1], 1)),
        ("a file left out", &|_| aged(&paths[2], 1)),
        ("a file that is gone", &|_| std::fs::rename(&paths[2], &gone).unwrap()),
    ];
    for (what, change) in state {
        let mut s = opened(&master);
        let plan = planned(&s, &json!({}));
        let token = json!({"preview": plan.token});
        change(&mut s);
        assert!(!plan.is_current(&s, &[]), "{what}");
        let done = call(&mut s, plan, token).unwrap();
        if gone.exists() {
            std::fs::rename(&gone, &paths[2]).unwrap();
        }
        files::set_preferred(FileLimits::DEFAULT).unwrap();
        sketches::set_max_points(sketches::DEFAULT_POINTS).unwrap();
        solidcraft_kernel::set_heals_tolerance_defects(true);
        assert_eq!((&done["committed"], disk(&paths) == before), (&json!(false), true), "{what}: {done}");
    }
    // Each candidate is asked for once, whatever links have it and by whatever names; this design's own file is none of them.
    let mut s = opened(&master);
    let (component, mut twin) = s.doc.links.iter().find(|(_, l)| l.path.ends_with("a.sc")).map(|(c, l)| (*c, l.clone())).unwrap();
    s.doc_mut().links.insert(component + 1000, twin.clone());
    twin.path = master.display().to_string();
    s.doc_mut().links.insert(component + 1001, twin.clone());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&paths[0], dir.join("alias.sc")).unwrap();
        twin.path = dir.join("alias.sc").display().to_string();
        s.doc_mut().links.insert(component + 1002, twin.clone());
    }
    twin.path = dir.join("missing.sc").display().to_string();
    s.doc_mut().links.insert(component + 1003, twin);
    let plan = planned(&s, &json!({}));
    let mut candidates: Vec<_> = paths.iter().map(|p| p.display().to_string()).collect();
    candidates.push(dir.join("missing.sc").display().to_string());
    assert_eq!(plan.stamps.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(), candidates);
    aged(&master, 3);
    super::ASKED.with(|a| a.borrow_mut().1.clear());
    assert!(plan.is_current(&s, &[]));
    assert_eq!(super::ASKED.with(|a| a.borrow().1.len()), candidates.len(), "one question each");
    std::fs::write(dir.join("missing.sc"), b"there now").unwrap();
    assert!(!plan.is_current(&s, &[]), "one that could not be read");
    std::fs::remove_file(dir.join("missing.sc")).unwrap();
    let mut s = opened(&master);
    let asked: [(Value, bool); 6] = [
        (json!({"preview": "another"}), true),
        (json!({"dry_run": true}), true),
        (json!({"files": [paths[0]]}), true),
        (json!({"files": []}), true),
        (json!({"files": 3}), false),
        (json!({"preview": null}), false),
    ];
    for (mut p, answered) in asked {
        let plan = planned(&s, &json!({}));
        let token = json!(plan.token);
        p.as_object_mut().unwrap().entry("preview").or_insert(token);
        let token = plan.token.clone();
        let done = call(&mut s, plan, p.clone());
        assert!(done.as_ref().is_ok_and(|d| d["preview"] != token) == answered, "{p}: prepared again");
        assert!(done.is_ok() == answered && done.is_ok_and(|d| d["committed"] == false) == answered, "{p}");
        assert!(disk(&paths) == before, "{p}");
    }
    // A touched file with the same bytes: the plan is dropped, and the write goes its ordinary way.
    let plan = planned(&s, &json!({}));
    let token = json!({"preview": plan.token});
    aged(&paths[2], 2);
    s.offer_link_values(Some(plan), Vec::new());
    assert!(s.scratch().offered_link_values.is_none(), "a copy has none");
    assert_eq!(states(&run(&mut s, "component.write_link_values", token)), ["saved", "unchanged", "left_out"]);
    let plan = planned(&s, &json!({}));
    s.offer_link_values(Some(plan), Vec::new());
    s.replace_design(Session::default());
    assert!(s.offered_link_values.is_none(), "nor has another design in its place");
    let plan = planned(&opened(&master), &json!({}));
    s.offer_link_values(Some(plan), Vec::new());
    s.withdraw_link_values();
    assert!(s.offered_link_values.is_none());
    let _ = std::fs::remove_dir_all(dir);
}

/// A preview made apart from the command answers as its dry run does: the host's check, the strict and the warning parameter checks, the
/// browser build, a component that is gone, Cancel (no plan then); a panic in it is an error.
#[test]
fn a_preview_made_apart_answers_as_the_dry_run() {
    let dir = folder("apart");
    let door = dir.join("door.sc");
    save_part(&door, "h", "5 mm", &[]);
    let mut s = master(&dir, &[(&door, "Door")], "7 mm");
    let both = |s: &mut Session, p: Value| {
        let mut asked = p.clone();
        asked["dry_run"] = json!(true);
        let (copy, caller, given) = (s.scratch(), Caller::current(), p.clone());
        let mut copy = copy;
        copy.path.clone_from(&s.path);
        copy.param_check = s.param_check;
        let progress = solidcraft_doc::progress::current();
        let hooks = (super::BROWSER_STORAGE.with(std::cell::Cell::get), super::PANIC_PREPARING.with(std::cell::Cell::get));
        let preview = move || {
            super::BROWSER_STORAGE.with(|b| b.set(hooks.0));
            super::PANIC_PREPARING.with(|p| p.set(hooks.1));
            solidcraft_doc::progress::watch_nested(progress, || copy.preview_link_values(&caller, &given, &[])).map_err(|e| e.to_string())
        };
        let apart = std::thread::spawn(preview).join().unwrap();
        let ran = s.execute("component.write_link_values", &asked).map_err(|e| e.to_string());
        assert_eq!(apart.as_ref().map(|(reply, _)| reply).map_err(Clone::clone), ran.as_ref().map_err(Clone::clone), "{p}");
        apart.map(|(reply, plan)| (reply, plan.is_some()))
    };
    for p in [json!({}), json!({"component": "Door"}), json!({"files": []})] {
        assert!(both(&mut s, p).is_ok_and(|(_, plan)| plan));
    }
    let odd = json!({"files": [], "odd": 1});
    for (level, warned) in [(crate::schema::ParamCheck::Warn, true), (crate::schema::ParamCheck::Strict, false)] {
        s.param_check = level;
        assert_eq!(both(&mut s, odd.clone()).is_ok_and(|(reply, _)| reply["param_warnings"][0].is_string()), warned);
    }
    s.param_check = crate::schema::ParamCheck::Off;
    assert!(both(&mut s, json!({"component": 999})).is_err());
    super::BROWSER_STORAGE.with(|b| b.set(true));
    assert!(both(&mut s, json!({})).is_err());
    super::BROWSER_STORAGE.with(|b| b.set(false));
    s.set_command_check(Some(Arc::new(|_, _, _| Err("not here".into()))));
    assert!(both(&mut s, json!({})).is_err_and(|e| e.contains("not here")));
    // The host's check sees the folders and the hosts of the caller, on whatever thread it runs.
    use solidcraft_io::vfs;
    s.set_command_check(Some(Arc::new(|_, _, _| {
        let here = (vfs::current_scope().is_some(), vfs::check_design_path("//once.example/share/a.sc", None).is_ok());
        Err(format!("{here:?}"))
    })));
    let scope = Some(vfs::PathScope::new([dir.clone()]));
    let [plain, scoped, allowed] = [
        both(&mut s, json!({})),
        vfs::scoped(scope, || both(&mut s, json!({}))),
        vfs::allowing_hosts(&["once.example".to_owned()], || both(&mut s, json!({}))),
    ]
    .map(|r| r.unwrap_err());
    assert!(plain != scoped && plain != allowed && scoped.contains("true"), "{plain} {scoped} {allowed}");
    s.set_command_check(None);
    let progress = Arc::new(solidcraft_doc::progress::Progress::default());
    progress.cancel();
    let stopped = solidcraft_doc::progress::watch(progress, || both(&mut s, json!({}))).unwrap();
    assert!(!stopped.1 && stopped.0["files"] == json!([]), "{stopped:?}");
    super::PANIC_PREPARING.with(|p| p.set(true));
    let failed = both(&mut s, json!({})).unwrap_err();
    super::PANIC_PREPARING.with(|p| p.set(false));
    assert!(failed.contains("a test's panic"), "{failed}");
    let _ = std::fs::remove_dir_all(dir);
}

/// Cancel, wherever it comes in a prepare: the disk is asked for no other file after it, and there is no plan.
#[test]
fn a_cancelled_prepare_asks_the_disk_for_no_other_file() {
    use solidcraft_doc::progress::{Progress, watch};
    let dir = folder("cancelled");
    let (_, paths) = files(&dir, &[Made::Ready, Made::Ready, Made::Unchanged, Made::Stopped], 0);
    let s = opened(&dir.join("master.sc"));
    s.open_designs.set(["t1.sc", "t2.sc"].map(|tab| dir.join(tab).display().to_string()));
    let p = json!({"files": paths});
    let run = |at: Option<usize>| {
        super::ASKED.with(|a| *a.borrow_mut() = (at, Vec::new()));
        let planned = watch(Arc::new(Progress::default()), || prepare(&s, &Request::read(&s, &p, false).unwrap()).is_some());
        let names = super::ASKED.with(|a| std::mem::take(&mut a.borrow_mut().1));
        super::ASKED.with(|a| *a.borrow_mut() = (None, Vec::new()));
        // A file and its backup are one.
        (planned, names.iter().map(|f| f.file_name().unwrap().to_string_lossy().replace(".bak", "")).collect::<Vec<_>>())
    };
    let (planned, all) = run(None);
    assert!(planned && paths.iter().all(|p| all.iter().any(|f| p.ends_with(f))) && ["t1.sc", "t2.sc"].iter().all(|t| all.contains(&t.to_string())));
    for at in 1..=all.len() {
        let (planned, asked) = run(Some(at));
        let after: Vec<_> = asked[at..].iter().filter(|f| **f != asked[at - 1] && *f != "master.sc").collect();
        assert!(!planned && asked[..at] == all[..at] && after.is_empty(), "cancelled at {at}, {}: then {after:?}", asked[at - 1]);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// `<file>.bak` holds the version replaced, and a second write keeps the one just before it; a JSON file stays JSON, a container a
/// container, and what a container alone can hold stays in it.
#[test]
fn a_write_keeps_the_version_it_replaces_and_the_files_own_format() {
    let dir = folder("format");
    let (plain, packed) = (dir.join("plain.sc"), dir.join("packed.sc"));
    run(&mut save_part(&plain, "h", "5 mm", &[]), "file.save", json!({"path": plain, "format": "json"}));
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend([0, 0, 0, 20, 0, 0, 0, 10, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let mut part = save_part(&packed, "h", "5 mm", &[]);
    run(&mut part, "canvas.decal", json!({"path": crate::tests::image_file(&png), "face": [5, 10, 5], "width": 6, "name": "Logo"}));
    run(&mut part, "file.save", json!({}));
    let container = |path: &Path| solidcraft_io::is_design_container(&std::fs::read(path).unwrap());
    assert_eq!((container(&plain), container(&packed)), (false, true));
    let mut s = master(&dir, &[(&plain, "Plain"), (&packed, "Packed")], "7 mm");
    assert!(opened(&plain).doc.written_from.is_empty(), "a design never written names no one");
    for value in ["7 mm", "9 mm"] {
        run(&mut s, "parameters.change", json!({"name": "value", "expression": value}));
        let before = disk(&[plain.clone(), packed.clone()]);
        assert_eq!(states(&write(&mut s, json!({}))), ["saved", "saved"]);
        assert_eq!((container(&plain), container(&packed)), (false, true), "each keeps its format");
        for path in [&plain, &packed] {
            assert_eq!(opened(path).doc.written_from["h"], ["master"], "kept in either format");
        }
        for (path, before) in [&plain, &packed].into_iter().zip(before) {
            assert_eq!(std::fs::read(backup(path)).ok(), before[0], "the version just before");
            assert_eq!(opened(path).doc.own_parameter_values().get("h").map(String::as_str), Some(value));
        }
        assert_eq!(opened(&packed).doc.canvases.len(), 1);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A link that kept its bodies leaves its file out with the link's own reason (also when the file was put back as it was), a healthy sibling
/// is saved; a link with no record names Update Links; a formula in the file that decides otherwise is not written over.
#[test]
fn a_kept_link_a_missing_record_and_a_formula_leave_their_file_out_and_a_healthy_sibling_is_written() {
    let dir = folder("kept");
    let [kept, healthy, formula] = ["kept.sc", "healthy.sc", "formula.sc"].map(|file| dir.join(file));
    save_part(&kept, "h", "5 mm", &[]);
    save_part(&healthy, "h", "5 mm", &[]);
    save_part(&formula, "h", "w + 1 mm", &[("w", "4 mm", "mm")]);
    let mut s = master(&dir, &[(&kept, "Kept"), (&healthy, "Healthy"), (&formula, "Formula")], "5 mm");
    // The kept file changes, a value edit keeps that link's bodies, and the file is put back with the same bytes.
    let original = std::fs::read(&kept).unwrap();
    save_part(&kept, "h", "6 mm", &[]);
    let edit = run(&mut s, "parameters.change", json!({"name": "value", "expression": "8 mm"}));
    assert!(edit.to_string().contains("Kept keeps its bodies"), "{edit}");
    assert_eq!(row(&preview(&mut s, json!({})), "kept.sc")["reason"], "kept_bodies", "and its file changed");
    std::fs::write(&kept, &original).unwrap();
    // Saved and opened again: the design has not followed its links since it was opened.
    run(&mut s, "file.save", json!({}));
    let mut s = opened(&dir.join("master.sc"));
    let (model, steps) = (s.model.state(), s.undo.len());
    let done = write(&mut s, json!({}));
    assert!(done.get("linked").is_none() && done.get("link_warnings").is_none(), "recording the reads drives nothing: {done}");
    assert!(Arc::ptr_eq(&model, &s.model.state()) && s.undo.len() == steps + 1, "bodies as they were, one step");
    let (read, saved) = (digest(&healthy), link(&s, "healthy.sc"));
    assert_eq!((&saved.file_sha256, &saved.parameter_source_sha256), (&Some(read.clone()), &Some(read)));
    assert_eq!(saved.parameter_source_values.as_ref().and_then(|v| v.get("h")), Some(&json!("8 mm")));
    assert_eq!((&row(&done, "kept.sc")["reason"], &row(&done, "healthy.sc")["state"]), (&json!("kept_bodies"), &json!("saved")), "{done}");
    assert!(row(&done, "kept.sc")["detail"].as_str().unwrap().starts_with("Kept keeps its bodies: its bodies were made with other"), "{done}");
    // The formula's h stays a formula; the file can't hold 8 mm.
    assert_eq!(row(&done, "formula.sc")["reason"], "not_as_passed", "{done}");
    assert!(row(&done, "formula.sc")["detail"].as_str().unwrap().contains("`h` would be 5 mm"), "{done}");
    assert_eq!(std::fs::read(&kept).unwrap(), original);
    assert!(opened(&formula).doc.written_from.is_empty(), "a file left out names no one");
    // A formula that already agrees beside a changed input: the input is written, the formula stays one.
    run(&mut s, "component.link_parameters", json!({"component": "Formula", "set": {"w": "value - 1 mm", "h": "value"}}));
    assert_eq!(row(&write(&mut s, json!({"component": "Formula"})), "formula.sc")["state"], "saved");
    assert_eq!(opened(&formula).doc.param("h").map(|p| p.expr.as_str()), Some("w + 1 mm"));
    assert_eq!(opened(&formula).doc.written_from, [("w".to_owned(), vec!["master".to_owned()])].into(), "the one that agreed names no one");
    // Cancel before anything is prepared, for a preview and a write alike.
    let progress = Arc::new(solidcraft_doc::progress::Progress::default());
    progress.cancel();
    let shown = preview(&mut s, json!({}));
    let before = disk(&[healthy.clone(), formula.clone()]);
    for (p, at) in
        [(json!({"dry_run": true}), None), (json!({"preview": shown["preview"]}), None), (json!({"preview": shown["preview"]}), Some(usize::MAX))]
    {
        super::CANCEL_AT.with(|c| c.set(at));
        let progress = at.map_or_else(|| progress.clone(), |_| Default::default());
        let stopped = solidcraft_doc::progress::watch(progress, || run(&mut s, "component.write_link_values", p));
        super::CANCEL_AT.with(|c| c.set(None));
        assert_eq!((&stopped["committed"], &stopped["files"], &stopped["preview"]), (&json!(false), &json!([]), &Value::Null), "{stopped}");
        assert!(stopped["reason"].as_str().is_some_and(|why| why.contains("cancelled")), "{stopped}");
    }
    assert_eq!(disk(&[healthy.clone(), formula.clone()]), before);
    // An older link that sets parameters by name and kept no list of them: this design newly has one its file has.
    run(&mut s, "parameters.add", json!({"name": "w", "expression": "3 mm"}));
    let at = *s.doc.links.iter().find(|(_, l)| l.path.ends_with("formula.sc")).unwrap().0;
    let older = s.doc_mut().links.get_mut(&at).unwrap();
    let values = older.parameters.clone();
    (older.parameters_by_name, older.parameter_units) = (true, Default::default());
    older.parameter_expressions.remove("w");
    older.parameters.remove("w");
    assert_eq!(row(&preview(&mut s, json!({})), "formula.sc")["reason"], "kept_bodies");
    let older = s.doc_mut().links.get_mut(&at).unwrap();
    (older.parameters_by_name, older.parameters) = (false, values);
    // A value that changed and, after it, an expression that no longer works out: the expression is the reason. No record of what was read.
    run(&mut s, "component.link_parameters", json!({"component": "Formula", "set": {"w": "value - 1 mm", "h": "value"}}));
    for l in s.doc_mut().links.values_mut() {
        if l.path.ends_with("formula.sc") {
            l.parameter_expressions.insert("h".into(), "3 mm".into());
            l.parameter_expressions.insert("w".into(), "gone + 1 mm".into());
        } else {
            l.file_sha256 = None;
        }
    }
    let shown = preview(&mut s, json!({}));
    assert!(row(&shown, "formula.sc")["detail"].as_str().unwrap().contains("`w` = `gone + 1 mm`"), "{shown}");
    assert_eq!(row(&shown, "healthy.sc")["reason"], "not_as_read");
    assert!(row(&shown, "healthy.sc")["detail"].as_str().unwrap().contains("run Update Links"), "{shown}");
    let _ = std::fs::remove_dir_all(dir);
}

/// The record update is not an edit links follow. With no drive waiting, the next edit drives nothing and the kept sibling stays kept;
/// with an undone edit's drive waiting, the write drives nothing and the drive stays waiting for the next edit.
#[test]
fn the_record_update_drives_nothing_and_a_waiting_drive_stays_waiting() {
    let dir = folder("drive");
    let (kept, healthy) = (dir.join("kept.sc"), dir.join("healthy.sc"));
    save_part(&kept, "h", "5 mm", &[]);
    save_part(&healthy, "h", "5 mm", &[]);
    let mut s = master(&dir, &[(&kept, "Kept"), (&healthy, "Healthy")], "5 mm");
    let original = std::fs::read(&kept).unwrap();
    std::fs::write(&kept, [original, b" ".to_vec()].concat()).unwrap();
    let quiet = |reply: &Value| reply.get("linked").is_none() && reply.get("link_warnings").is_none();
    for (value, undone) in [("8 mm", false), ("9 mm", true)] {
        let edit = run(&mut s, "parameters.change", json!({"name": "value", "expression": value}));
        assert!(edit.to_string().contains("Kept keeps its bodies"), "{edit}");
        if undone {
            run(&mut s, "parameters.add", json!({"name": "other", "expression": "1 mm"}));
            run(&mut s, "edit.undo", json!({}));
        }
        let model = s.model.state();
        let done = write(&mut s, json!({}));
        assert!(row(&done, "healthy.sc")["state"] == "saved" && quiet(&done), "the write drives nothing: {done}");
        assert!(Arc::ptr_eq(&model, &s.model.state()));
        let next = run(
            &mut s,
            "component.rename",
            json!({"component": format!("Healthy{}", if undone { "0" } else { "" }),
            "name": format!("Healthy{}", u8::from(undone))}),
        );
        assert_eq!(next.to_string().contains("Kept keeps its bodies"), undone, "only an undone edit's drive was waiting: {next}");
        assert!(undone || quiet(&next), "{next}");
    }
    // Written, taken back with its file, and written again: the records are then as they were last followed, and the drive Undo left
    // waiting still waits.
    let plain = dir.join("plain.sc");
    run(&mut save_part(&plain, "h", "5 mm", &[]), "file.save", json!({"path": plain, "format": "json"}));
    let mut s = master(&dir, &[(&plain, "Plain")], "7 mm");
    write(&mut s, json!({}));
    assert!(!super::super::parameters::drive_waiting(&s));
    run(&mut s, "edit.undo", json!({}));
    std::fs::copy(backup(&plain), &plain).unwrap();
    let waiting = (super::super::parameters::drive_waiting(&s), states(&write(&mut s, json!({})))[0] == "saved");
    assert_eq!((waiting, super::super::parameters::drive_waiting(&s)), ((true, true), true));
    let _ = std::fs::remove_dir_all(dir);
}

/// A file open in a tab is left out and untouched; a placement chosen whose file another placement asks other values of is a conflict,
/// whatever the selection; the record update is one undo step; text parameters are passed over; the browser build refuses.
#[test]
fn a_tab_a_conflict_hidden_by_a_selection_undo_text_and_the_browser_build() {
    let dir = folder("tab");
    let (door, shelf) = (dir.join("door.sc"), dir.join("shelf.sc"));
    save_part(&door, "h", "5 mm", &[]);
    save_part(&shelf, "h", "5 mm", &[("label", "Shelf", "text")]);
    let mut s = master(&dir, &[(&door, "Door"), (&shelf, "Shelf")], "7 mm");
    run(&mut s, "component.insert_design", json!({"path": door, "name": "Door 2", "parameter_expressions": {"h": "9 mm"}}));
    run(&mut s, "component.insert_design", json!({"path": shelf, "name": "Shelf 2"}));
    let before = disk(&[door.clone(), shelf.clone()]);
    for (chosen, stopped, other) in [("Door", "door.sc", "shelf.sc"), ("Door 2", "door.sc", "shelf.sc")] {
        let shown = preview(&mut s, json!({"component": chosen}));
        assert_eq!((&row(&shown, stopped)["reason"], &row(&shown, other)["reason"]), (&json!("conflict"), &json!("not_chosen")), "{shown}");
    }
    s.open_designs.set([&door, &shelf].map(|file| file.display().to_string()));
    let done = write(&mut s, json!({}));
    assert_eq!(row(&done, "door.sc")["reason"], "open_in_tab", "{done}: the earlier reason is said");
    assert_eq!(row(&done, "shelf.sc")["detail"], "open in a tab: write from there, or close it");
    assert_eq!(disk(&[door.clone(), shelf.clone()]), before, "files in tabs are untouched");
    // A write replaces the backup too: that of the shelf is open in a tab, then it is what this design was opened as.
    let (bak, own) = (backup(&shelf), s.path.clone());
    s.open_designs.set([bak.display().to_string()]);
    let shown = preview(&mut s, json!({}));
    assert_eq!((&row(&shown, "shelf.sc")["reason"], &row(&shown, "door.sc")["reason"]), (&json!("open_in_tab"), &json!("conflict")), "{shown}");
    s.open_designs.set([]);
    assert_eq!(row(&preview(&mut s, json!({})), "shelf.sc")["state"], "ready");
    s.path = Some(bak.display().to_string());
    let done = write(&mut s, json!({}));
    assert_eq!((&row(&done, "shelf.sc")["reason"], disk(&[door.clone(), shelf.clone()])), (&json!("open_in_tab"), before), "{done}");
    s.path = own;
    // A copy shares the list, and so does another design in its place.
    let mut copy = s.scratch();
    copy.replace_design(Session::default());
    s.open_designs.set([]);
    s.open_designs.moved(None, "later.sc");
    assert_eq!(copy.open_designs.files(), ["later.sc"], "one list");
    s.open_designs.moved(Some("later.sc"), "last.sc");
    assert_eq!(copy.open_designs.files(), ["last.sc"]);
    // Two tabs saved as one file: one of them saved elsewhere leaves the other's.
    s.open_designs.set(["both.sc", "both.sc"].map(str::to_owned));
    s.open_designs.moved(Some("both.sc"), "other.sc");
    assert_eq!(copy.open_designs.files(), ["both.sc", "other.sc"]);
    s.open_designs.set([]);
    // The shelf, chosen by the placement that passes it nothing, is written; both placements record it; its text is as it was.
    let recorded = link(&s, "shelf.sc").file_sha256.clone();
    let steps = s.undo.len();
    assert_eq!(row(&write(&mut s, json!({"component": "Shelf 2"})), "shelf.sc")["state"], "saved");
    assert_eq!(opened(&shelf).doc.text_param("label").map(|t| t.text.clone()), Some("Shelf".to_string()));
    let all = |s: &Session, read: &Option<String>| s.doc.links.values().filter(|l| l.path.ends_with("shelf.sc")).all(|l| l.file_sha256 == *read);
    let now = Some(digest(&shelf));
    assert!(all(&s, &now) && now != recorded && s.undo.len() == steps + 1);
    run(&mut s, "edit.undo", json!({}));
    assert!(all(&s, &recorded));
    run(&mut s, "edit.redo", json!({}));
    assert!(all(&s, &now));
    super::BROWSER_STORAGE.with(|b| b.set(true));
    let refused = [json!({"dry_run": true}), json!({"preview": "token"})].map(|p| s.execute("component.write_link_values", &p));
    super::BROWSER_STORAGE.with(|b| b.set(false));
    assert!(refused.into_iter().all(|r| r.is_err_and(|e| e.to_string().contains("no backup"))));
    let _ = std::fs::remove_dir_all(dir);
}

/// A signed design is left out and untouched. Designs that link another design, by its bodies or a STEP copy of them, or whose drawing shows
/// one, are prepared as any design is and written, as their sibling is: a link inside that passes no values follows nothing. A part made
/// from memory links no file. A design saved over a file it links is never one of its own rows.
#[test]
fn a_signed_design_and_the_masters_own_file_are_not_written_and_designs_with_links_are() {
    let dir = folder("left-out");
    let [signed, linking, step, drawn, leaf, own] = ["signed.sc", "linking.sc", "step.sc", "drawn.sc", "leaf.sc", "own.sc"].map(|f| dir.join(f));
    for path in [&signed, &leaf, &own] {
        save_part(path, "h", "5 mm", &[]);
    }
    // Signature records that can't be read are signature records.
    let mut container = zip::ZipWriter::new_append(std::fs::File::options().read(true).write(true).open(&signed).unwrap()).unwrap();
    container.start_file("provenance/log.cbor", zip::write::SimpleFileOptions::default()).unwrap();
    container.finish().unwrap();
    // The leaf holds a component made from memory, which names no file.
    let mut part = opened(&leaf);
    let memory = solidcraft_doc::DesignLink { path: String::new(), ..Default::default() };
    part.doc_mut().links.insert(7, memory);
    run(&mut part, "file.save", json!({}));
    let mut part = save_part(&linking, "h", "5 mm", &[]);
    run(&mut part, "component.insert_design", json!({"path": leaf, "name": "Leaf"}));
    run(&mut part, "file.save", json!({}));
    // A linked STEP file is a link to another file too, as is a drawing's source.
    for l in part.doc_mut().links.values_mut() {
        l.step_names = Some("file".into());
    }
    run(&mut part, "file.save_as", json!({"path": step}));
    let mut part = save_part(&drawn, "h", "5 mm", &[]);
    run(&mut part, "drawing.create", json!({}));
    Arc::make_mut(&mut part.doc_mut().drawings[0]).sources[0].path = Some("leaf.sc".into());
    run(&mut part, "file.save", json!({}));
    let parts = [(&signed, "Signed"), (&linking, "Linking"), (&step, "Step"), (&drawn, "Drawn"), (&leaf, "Leaf"), (&own, "Own")];
    let mut s = master(&dir, &parts.map(|(path, name)| (path.as_path(), name)), "7 mm");
    // Save refuses a design over a file it links, so the file gets there as a copy does it.
    let aside = dir.join("aside.sc");
    run(&mut s, "file.save_as", json!({"path": aside}));
    std::fs::copy(&aside, &own).unwrap();
    s.path = Some(own.display().to_string());
    let untouched = [signed, own];
    let before = disk(&untouched);
    let done = write(&mut s, json!({}));
    assert_eq!(done["files"].as_array().unwrap().len(), 5, "never its own row: {done}");
    assert_eq!(row(&done, "signed.sc")["reason"], "signed", "{done}");
    for file in ["linking.sc", "step.sc", "drawn.sc", "leaf.sc"] {
        assert_eq!(row(&done, file)["state"], "saved", "{file}: {done}");
    }
    assert_eq!(disk(&untouched), before, "{done}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A tab's name is worked out by the disk, `..` after a symbolic link too, as it was opened; a link's and a chosen name first by its text.
/// A backup open in a tab is found by any name too. A file reached through a symbolic-linked folder is left out, and a selection
/// whose alias names another file after the preview writes nothing.
#[cfg(unix)]
#[test]
fn names_are_one_files_names_and_a_name_through_a_symbolic_link_is_not_written() {
    use std::os::unix::fs::symlink;
    let dir = folder("names");
    let (project, parts) = (dir.join("project"), dir.join("parts"));
    std::fs::create_dir_all(parts.join("subdir")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    symlink(parts.join("subdir"), project.join("alias")).unwrap();
    let (far, near) = (parts.join("door.sc"), project.join("near.sc"));
    for path in [&far, &near, &parts.join("subdir/c.sc")] {
        save_part(path, "h", "5 mm", &[]);
    }
    let mut s = master(&project, &[(&far, "Far"), (&near, "Near"), (&project.join("alias/c.sc"), "C")], "7 mm");
    let before = disk(std::slice::from_ref(&far));
    let tab = project.join("alias/../door.sc").display().to_string();
    s.open_designs.set([tab]);
    let chosen = json!({"files": ["alias/../near.sc", "../parts/door.sc", "alias/c.sc"]});
    let shown = preview(&mut s, chosen.clone());
    assert_eq!((&row(&shown, "door.sc")["reason"], &row(&shown, "near.sc")["state"]), (&json!("open_in_tab"), &json!("ready")), "{shown}");
    assert_eq!(row(&shown, "c.sc")["reason"], "named_otherwise", "{shown}");
    // Its backup, by a name through the symbolic link: a file there is, one that is gone, and one the backup is a symbolic link to.
    for made in 0..3 {
        match made {
            0 => _ = std::fs::copy(&far, backup(&far)).unwrap(),
            1 => std::fs::remove_file(backup(&far)).unwrap(),
            _ => symlink(parts.join("subdir/c.sc"), backup(&far)).unwrap(),
        }
        s.open_designs.set([project.join(if made < 2 { "alias/../door.sc.bak" } else { "alias/c.sc" }).display().to_string()]);
        assert_eq!(row(&preview(&mut s, json!({})), "door.sc")["reason"], "open_in_tab", "{made}");
    }
    std::fs::remove_file(backup(&far)).unwrap();
    assert_eq!(disk(std::slice::from_ref(&far)), before, "the file in the tab is untouched");
    s.open_designs.set([]);
    // The alias picks one file for the preview, then names another.
    let (pick, chosen) = (project.join("pick.sc"), json!({"files": [project.join("pick.sc")]}));
    symlink(&far, &pick).unwrap();
    let shown = preview(&mut s, chosen.clone());
    assert_eq!((&row(&shown, "door.sc")["state"], &row(&shown, "near.sc")["reason"]), (&json!("ready"), &json!("not_chosen")), "{shown}");
    std::fs::remove_file(&pick).unwrap();
    symlink(&near, &pick).unwrap();
    assert_eq!(write_shown(&mut s, chosen, &shown)["committed"], false);
    assert_eq!(disk(std::slice::from_ref(&far)), before);
    // A name is one of the design's links' whatever folder the program runs in, for a caller kept to the project's folder; the tabs are
    // the window's, wherever they are.
    let scope = solidcraft_io::vfs::PathScope::new([project.clone()]);
    let scoped = |s: &mut Session| solidcraft_io::vfs::scoped(Some(scope.clone()), || preview(s, json!({"files": ["near.sc"]})));
    let shown = scoped(&mut s);
    assert_eq!((&row(&shown, "near.sc")["state"], &row(&shown, "door.sc")["reason"]), (&json!("ready"), &json!("unreadable")), "{shown}");
    symlink(&far, backup(&near)).unwrap();
    s.open_designs.set([far.display().to_string()]);
    assert_eq!(row(&scoped(&mut s), "near.sc")["reason"], "open_in_tab");
    std::fs::remove_file(backup(&near)).unwrap();
    s.open_designs.set([]);
    // A master and a tab on one server, which nothing else allows: the tab's file is the linked one, and the master's own is the master's.
    let share = |path: &Path| format!("/{}", path.display());
    let mut near_master = master(&project, &[(&near, "Near"), (&far, "Own")], "7 mm");
    for l in near_master.doc_mut().links.values_mut() {
        l.path = share(if l.path.ends_with("near.sc") { &near } else { &far });
    }
    near_master.path = Some(share(&far));
    near_master.open_designs.set([share(&near)]);
    let shown = preview(&mut near_master, json!({}));
    assert_eq!((shown["files"].as_array().unwrap().len(), &shown["files"][0]["reason"]), (1, &json!("open_in_tab")), "{shown}");
    // A refused spelling that, made whole, reads as the door is another file: as a choice it chooses nothing, and as a link it stops only
    // its own row.
    let refused = format!("/{}", far.display());
    assert!(super::super::link_refused(None, &refused).is_err(), "{refused} is refused");
    assert_eq!(row(&preview(&mut s, json!({"files": [refused]})), "door.sc")["reason"], "not_chosen");
    let at = *s.doc.links.iter().find(|(_, l)| l.path.ends_with("c.sc")).unwrap().0;
    // Nor is it the door's backup that such a spelling names.
    std::fs::copy(&far, backup(&far)).unwrap();
    s.doc_mut().links.get_mut(&at).unwrap().path = format!("/{}", backup(&far).display());
    assert_eq!(row(&preview(&mut s, json!({})), "door.sc")["state"], "ready");
    s.doc_mut().links.get_mut(&at).unwrap().path = refused.clone();
    let done = write(&mut s, json!({}));
    let paths: Vec<_> = done["files"].as_array().unwrap().iter().map(|f| (f["path"].as_str().unwrap(), f["state"].as_str().unwrap())).collect();
    assert!(paths.contains(&(refused.as_str(), "left_out")) && paths.contains(&(far.to_str().unwrap(), "saved")), "{done}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A write replaces the backup too, so a file whose backup is a file any link of this design names is left out, with both as they were:
/// whatever it is linked by, passing values or not, a design or not, or only a drawing's source, and for a caller kept to the door's folder.
#[cfg(unix)]
#[test]
fn a_file_whose_backup_this_design_links_is_left_out_and_both_are_untouched() {
    use std::os::unix::fs::symlink;
    let kinds = ["plain", "values", "step", "drawing"].into_iter().flat_map(|kind| [(true, kind), (false, kind)]);
    for (through, kind) in kinds {
        let dir = folder("pair");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let (door, reference, beside) = (project.join("door.sc"), dir.join("reference.sc"), project.join("beside.sc"));
        for (path, own) in [(&door, "5 mm"), (&reference, "6 mm"), (&beside, "5 mm")] {
            save_part(path, "h", own, &[]);
        }
        // The backup is the reference, or the name the reference is linked by is a symbolic link to it.
        if through {
            std::fs::rename(&reference, backup(&door)).unwrap();
            symlink(backup(&door), &reference).unwrap();
        } else {
            symlink(&reference, backup(&door)).unwrap();
        }
        let mut s = master(&project, &[(&door, "Door"), (&beside, "Beside")], "7 mm");
        if kind == "drawing" {
            run(&mut s, "drawing.create", json!({}));
            Arc::make_mut(&mut s.doc_mut().drawings[0]).sources[0].path = Some(reference.display().to_string());
        } else {
            let passed = if kind == "values" { json!({"h": "value"}) } else { json!({}) };
            run(&mut s, "component.insert_design", json!({"path": reference, "name": "Reference", "parameter_expressions": passed}));
        }
        if kind == "step" {
            let at = *s.doc.links.iter().find(|(_, l)| l.path.ends_with("reference.sc")).unwrap().0;
            s.doc_mut().links.get_mut(&at).unwrap().step_names = Some("file".into());
        }
        let before = [disk(std::slice::from_ref(&door)), disk(std::slice::from_ref(&reference))];
        assert_ne!(before[0][0][0], before[1][0][0]);
        let kept_to = solidcraft_io::vfs::PathScope::new([project.clone()]);
        for (scope, chosen) in
            [(None, json!({"component": "Door"})), (Some(kept_to), json!({"component": "Door"})), (None, json!({"files": [door, beside]}))]
        {
            let done = solidcraft_io::vfs::scoped(scope, || write(&mut s, chosen.clone()));
            let row = row(&done, "door.sc");
            assert_eq!((&row["reason"], &row["detail"]), (&json!("open_in_tab"), &json!("its backup `door.sc.bak` is a file this design links")));
            let now = [disk(std::slice::from_ref(&door)), disk(std::slice::from_ref(&reference))];
            assert!(now == before, "{through} {kind}: {done}");
        }
        assert_eq!(opened(&beside).doc.own_parameter_values()["h"], "7 mm", "its sibling is written");
        // Once no link names it, the door is written.
        match kind {
            "drawing" => Arc::make_mut(&mut s.doc_mut().drawings[0]).sources[0].path = None,
            _ => drop(run(&mut s, "component.break_link", json!({"component": "Reference"}))),
        }
        assert_eq!(row(&write(&mut s, json!({"component": "Door"})), "door.sc")["state"], "saved");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Placements a file has beyond the one that passes values count, in either order: one whose linked bodies are gone, and one that selects
/// a configuration. The bytes of a file that only broken placements name are bound too; a selection gone by the write writes nothing.
#[test]
fn every_placement_of_a_file_stops_it_in_either_order_and_a_lost_selection_writes_nothing() {
    for order in [false, true] {
        let dir = folder(&format!("placements-{order}"));
        let [door, shelf, healthy] = ["door.sc", "shelf.sc", "healthy.sc"].map(|file| dir.join(file));
        save_part(&door, "h", "5 mm", &[]);
        save_part(&healthy, "h", "5 mm", &[]);
        let mut part = save_part(&shelf, "h", "5 mm", &[]);
        run(&mut part, "config.configure", json!({"params": ["h"]}));
        run(&mut part, "config.row", json!({"name": "Tall", "values": {"h": "30 mm"}}));
        run(&mut part, "file.save", json!({}));
        let mut s = master(&dir, &[(&healthy, "Healthy")], "7 mm");
        let passing = |s: &mut Session| {
            for (path, name) in [(&door, "Door"), (&shelf, "Shelf")] {
                run(s, "component.insert_design", json!({"path": path, "name": name, "parameter_expressions": {"h": "value"}}));
            }
        };
        let broken = |s: &mut Session, name: &str| {
            let at =
                run(s, "component.insert_design", json!({"path": door, "name": name, "parameter_expressions": {"h": "value"}}))["component"].as_u64();
            let feature = s.doc.links[&at.unwrap()].feature;
            s.doc_mut().features.retain(|f| f.id != feature);
        };
        if !order {
            passing(&mut s);
        }
        broken(&mut s, "Broken");
        run(&mut s, "component.insert_design", json!({"path": shelf, "name": "Tall shelf", "configuration": "Tall"}));
        if order {
            passing(&mut s);
        }
        let files = [door.clone(), shelf.clone(), healthy.clone()];
        let before = disk(&files);
        let shown = preview(&mut s, json!({"component": "Door"}));
        assert_eq!(row(&shown, "door.sc")["reason"], "unreadable", "{shown}");
        assert_eq!(row(&shown, "door.sc")["placements"].as_array().map(Vec::len), Some(2), "{shown}");
        assert_eq!(row(&shown, "shelf.sc")["reason"], "configuration", "{shown}");
        // A selection gone by the write: the new preview, nothing written.
        run(&mut s, "component.break_link", json!({"component": "Door"}));
        assert_eq!(write_shown(&mut s, json!({"component": "Door"}), &shown)["committed"], false);
        let shown = preview(&mut s, json!({}));
        assert_eq!((&row(&shown, "door.sc")["reason"], &row(&shown, "healthy.sc")["state"]), (&json!("unreadable"), &json!("ready")), "{shown}");
        assert_eq!(disk(&files), before);
        save_part(&door, "h", "6 mm", &[]);
        assert_eq!(write_shown(&mut s, json!({}), &shown)["committed"], false);
        assert_eq!(disk(&files)[1..], before[1..]);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// An ordinary drive path, an allowed network share and a verbatim spelling are each their own resolved name (the real path comes back
/// with a `\\?\` prefix): written, not left out as reached through a symbolic link, and saved through the spelling read.
#[cfg(windows)]
#[test]
fn an_ordinary_windows_path_is_not_taken_for_a_symbolic_link() {
    let dir = folder("windows");
    let door = dir.join("door.sc");
    save_part(&door, "h", "5 mm", &[]);
    let mut s = master(&dir, &[(&door, "Door")], "7 mm");
    assert_eq!(row(&preview(&mut s, json!({})), "door.sc")["state"], "ready");
    // The same folder through the computer's own share, that server allowed: its real path comes back as `\\?\UNC\…`.
    let drive = dir.display().to_string();
    let share = PathBuf::from(format!(r"\\localhost\{}${}", &drive[..1], &drive[2..]));
    solidcraft_io::vfs::allowing_hosts(&["localhost".to_owned()], || {
        let mut s = master(&share, &[(&share.join("door.sc"), "Door")], "8 mm");
        assert_eq!(row(&preview(&mut s, json!({})), "door.sc")["state"], "ready");
    });
    // Linked by its verbatim spelling: written through that spelling, the backup beside it.
    let verbatim = PathBuf::from(format!(r"\\?\{}", door.display()));
    let before = std::fs::read(&door).unwrap();
    let mut s = master(&dir, &[(&verbatim, "Door")], "9 mm");
    assert_eq!(row(&write(&mut s, json!({})), "door.sc")["state"], "saved");
    assert_eq!(std::fs::read(backup(&door)).unwrap(), before);
    let _ = std::fs::remove_dir_all(dir);
}

/// Every resolved path is compared in one form: Windows' verbatim forms as the ordinary ones.
#[test]
fn a_verbatim_windows_path_compares_as_the_ordinary_one() {
    let compared = |p: &str| crate::cmd::design_link::compared(Path::new(p));
    assert_eq!(compared(r"\\?\C:\work\door.sc"), r"C:\work\door.sc");
    assert_eq!(compared(r"\\?\UNC\server\share\door.sc"), r"\\server\share\door.sc");
    assert_eq!(compared(r"\\server\share\door.sc"), r"\\server\share\door.sc");
    assert_eq!(compared("/work/door.sc"), "/work/door.sc");
}

/// A design at `path` with the user parameter `h` (`own`) and a component `Inner` linking `to`, passing it `h`; saved with its linked
/// bodies or without them.
fn linking(path: &Path, own: &str, to: &Path, bodies: bool) {
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "h", "expression": own}));
    run(&mut s, "component.insert_design", json!({"path": to, "name": "Inner", "parameter_expressions": {"h": "h"}}));
    run(&mut s, "file.save", json!({"path": path, "linked_bodies": bodies}));
}

/// `s`'s links to `file` record it as it is now, as Update Links would leave them: a test changes a file after a design linked it.
fn record_now(s: &mut Session, file: &Path) {
    let read = digest(file);
    for l in s.doc_mut().links.values_mut().filter(|l| Path::new(&l.path).file_name() == file.file_name()) {
        (l.file_sha256, l.parameter_source_sha256) = (Some(read.clone()), Some(read.clone()));
    }
}

/// Every file under `dir`, with its bytes and time, and each folder's listing.
fn tree(dir: &Path) -> Vec<(PathBuf, Option<(Vec<u8>, std::time::SystemTime)>)> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
        match entry.is_dir() {
            true => all.extend([(entry.clone(), None)].into_iter().chain(tree(&entry))),
            false => all.push((entry.clone(), Some((std::fs::read(&entry).unwrap(), entry.metadata().unwrap().modified().unwrap())))),
        }
    }
    all.sort_by(|a, b| a.0.cmp(&b.0));
    all
}

/// The preview of `s`, made on a copy on a thread of its own, which has to answer within a minute: a loop never ends otherwise.
fn ends(s: &Session) -> Value {
    let mut copy = s.scratch();
    copy.path.clone_from(&s.path);
    let (tx, rx) = std::sync::mpsc::channel();
    let caller = Caller::current();
    std::thread::spawn(move || tx.send(copy.preview_link_values(&caller, &json!({}), &[]).map(|(reply, _)| reply).map_err(|e| e.to_string())));
    rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the preview ended").unwrap()
}

/// A design at `path` with the user parameter `h` (`own`) and a component `Inner` linking `to`, passing it `passes`, an expression over
/// `h`.
fn passing(path: &Path, own: &str, to: &Path, passes: &str) {
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "h", "expression": own}));
    run(&mut s, "component.insert_design", json!({"path": to, "name": "Inner", "parameter_expressions": {"h": passes}}));
    run(&mut s, "file.save", json!({"path": path}));
}

/// The top of each body of `s`, lowest first.
fn heights(s: &Session) -> Vec<f64> {
    let world = s.world_state().unwrap();
    let mut tops: Vec<f64> = world.bodies.iter().map(|b| solidcraft_kernel::measure(&b.body).unwrap().bbox.max.z).collect();
    tops.sort_by(f64::total_cmp);
    tops
}

fn all_at(tops: &[f64], at: f64) -> bool {
    !tops.is_empty() && tops.iter().all(|top| (top - at).abs() < 1e-6)
}

/// Three levels: the master passes `h` to the mid file, which passes twice its own `h` to the low file, which passes its own to the leaf
/// (a box `h` tall). The preview lists the three, each file that links another before it, with the values worked out here; it makes
/// nothing. A leaf that changes after the preview makes the write write nothing. The write saves the three, and each is saved holding
/// the one below as it is saved: its link records those bytes and its bodies are that file's. The master's next value edit drives every
/// level with no file said to have changed.
#[test]
fn three_levels_are_written_each_holding_the_one_below_as_it_is_saved() {
    let dir = folder("levels");
    let below = dir.join("below");
    std::fs::create_dir_all(&below).unwrap();
    let (leaf, low, mid) = (below.join("leaf.sc"), below.join("low.sc"), dir.join("mid.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    passing(&low, "6 mm", &leaf, "h");
    passing(&mid, "7 mm", &low, "h * 2");
    let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
    let before = tree(&dir);
    let shown = preview(&mut s, json!({}));
    assert_eq!((states(&shown), tree(&dir)), (vec!["ready"; 3], before), "a preview makes nothing: {shown}");
    let order: Vec<&str> = shown["files"].as_array().unwrap().iter().filter_map(|r| r["path"].as_str()).collect();
    assert_eq!(order, [&mid, &low, &leaf].map(|f| f.to_str().unwrap()), "each file that links another first");
    for (file, value) in [("mid.sc", "11 mm"), ("low.sc", "22 mm"), ("leaf.sc", "22 mm")] {
        assert_eq!(row(&shown, file)["changes"][0]["new"], value, "{file}: {shown}");
    }
    assert_eq!(row(&shown, "mid.sc")["records"], json!([low]), "{shown}");
    assert_eq!(row(&shown, "leaf.sc")["placements"][0]["in"], json!(low), "{shown}");
    // The leaf changes after the preview: the preview writes nothing.
    let leaf_bytes = std::fs::read(&leaf).unwrap();
    let other = folder("levels-other").join("leaf.sc");
    save_part(&other, "h", "5.5 mm", &[]);
    std::fs::copy(&other, &leaf).unwrap();
    let stale = write_shown(&mut s, json!({}), &shown);
    assert_eq!(stale["committed"], false, "{stale}");
    std::fs::write(&leaf, &leaf_bytes).unwrap();
    let done = write(&mut s, json!({}));
    assert_eq!(states(&done), ["saved"; 3], "{done}");
    for (file, from) in [(&mid, "master"), (&low, "mid"), (&leaf, "low")] {
        assert_eq!(opened(file).doc.written_from["h"], [from], "{file:?} names the design that links it");
    }
    for (owner, file) in [(&mid, &low), (&low, &leaf)] {
        let opened = opened(owner);
        let inner = opened.doc.links.values().next().unwrap();
        assert!(super::super::link_holds(inner, &std::fs::read(file).unwrap()), "{owner:?} records {file:?} as it is saved");
        assert!(all_at(&heights(&opened), 22.0), "{owner:?} holds the leaf 22 mm tall: {:?}", heights(&opened));
    }
    assert!(super::super::link_holds(link(&s, "mid.sc"), &std::fs::read(&mid).unwrap()), "the master records the mid file");
    let changed = run(&mut s, "parameters.change", json!({"name": "value", "expression": "12 mm"}));
    let warned = changed["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|w| w.contains("changed"));
    assert!(!warned && all_at(&heights(&s), 24.0), "the next edit drives every level: {changed} {:?}", heights(&s));
    let _ = std::fs::remove_dir_all(dir);
}

/// Each parameter written names the designs whose links passed its value, sorted, each once; a later write from another design names
/// that one instead.
#[test]
fn a_written_parameter_names_every_design_that_passed_it_until_another_write() {
    let dir = folder("named");
    let [leaf, b, a] = ["leaf.sc", "b.sc", "a.sc"].map(|f| dir.join(f));
    save_part(&leaf, "h", "5 mm", &[]);
    passing(&b, "5 mm", &leaf, "h");
    passing(&a, "5 mm", &leaf, "h");
    let mut s = master(&dir, &[(&a, "A"), (&b, "B")], "8 mm");
    assert_eq!(states(&write(&mut s, json!({}))), ["saved"; 3]);
    let names = |path: &Path| opened(path).doc.written_from["h"].clone();
    assert_eq!((names(&leaf), names(&a)), (vec!["a".to_owned(), "b".to_owned()], vec!["master".to_owned()]));
    let mut top = Session::default();
    run(&mut top, "parameters.add", json!({"name": "value", "expression": "9 mm"}));
    run(&mut top, "component.insert_design", json!({"path": leaf, "name": "Leaf", "parameter_expressions": {"h": "value"}}));
    run(&mut top, "file.save", json!({"path": dir.join("top.sc")}));
    assert_eq!(states(&write(&mut top, json!({}))), ["saved"]);
    assert_eq!(names(&leaf), ["top"]);
    let _ = std::fs::remove_dir_all(dir);
}

/// Three files `f1.sc` to `f3.sc` in `dir`, each with `h` (5 mm) and a box `h` tall, each linking the later ones `links` names (bit
/// `3 * j + i` for `f{j}` linking `f{i}`) passing `h` on; and the master, linking `f1.sc` and those `master` names (bit `i`), passing
/// `value` (11 mm). Every file is written at 11 mm.
fn levels(dir: &Path, master: u32, links: u32) -> (Session, Vec<PathBuf>) {
    let paths: Vec<PathBuf> = (1..=3).map(|i| dir.join(format!("f{i}.sc"))).collect();
    for j in (1..=3usize).rev() {
        let mut part = Session::default();
        run(&mut part, "parameters.add", json!({"name": "h", "expression": "5 mm"}));
        run(&mut part, "solid.box", json!({"length": 10, "width": 20, "height": "h", "body_name": "Box"}));
        for i in (j + 1..=3).filter(|i| links & (1 << (3 * j + i)) != 0) {
            run(&mut part, "component.insert_design", json!({"path": paths[i - 1], "name": format!("F{i}"), "parameter_expressions": {"h": "h"}}));
        }
        run(&mut part, "file.save", json!({"path": paths[j - 1]}));
    }
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "value", "expression": "11 mm"}));
    for i in (1..=3usize).filter(|i| *i == 1 || master & (1 << i) != 0) {
        run(&mut s, "component.insert_design", json!({"path": paths[i - 1], "name": format!("M{i}"), "parameter_expressions": {"h": "value"}}));
    }
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    (s, paths)
}

/// A failed save or Cancel stops what records the file, through every level, and nothing else: over three real files in every
/// arrangement (each may link any later one; the master links the first and any other), each file's save failed in turn and Cancel
/// coming before each, with and without an offered plan. Worked out here from the arrangement: the file is failed or cancelled; every
/// file that records it, through every level, is left out as `child_not_written`; every file saved records only files saved; a file not
/// saved that records one that was says so; and each file on disk is changed exactly when it is saved.
#[test]
fn a_failed_save_or_cancel_stops_what_records_the_file_and_nothing_else() {
    let mut arrangements = Vec::new();
    for master in [0u32, 4, 8, 12] {
        for links in 0..8u32 {
            let links = [(1usize, 2usize), (1, 3), (2, 3)]
                .iter()
                .enumerate()
                .filter(|(k, _)| links & (1 << k) != 0)
                .fold(0, |l, (_, (j, i))| l | (1 << (3 * j + i)));
            let linked = |j: usize, i: usize| links & (1 << (3 * j + i)) != 0;
            if (2..=3).all(|i| master & (1 << i) != 0 || (1..i).any(|j| linked(j, i))) {
                arrangements.push((master, links));
            }
        }
    }
    // Each arrangement on a thread of its own (the test's Cancel and failure are the thread's), with the kernel's stack.
    std::thread::scope(|scope| {
        let runs: Vec<_> = arrangements
            .iter()
            .enumerate()
            .map(|(n, &(master, links))| {
                std::thread::Builder::new().stack_size(16 << 20).spawn_scoped(scope, move || stops(n, master, links)).unwrap()
            })
            .collect();
        for run in runs {
            run.join().unwrap();
        }
    });
    assert!(arrangements.len() >= 16, "{}", arrangements.len());
}

/// [`a_failed_save_or_cancel_stops_what_records_the_file_and_nothing_else`] for one arrangement.
fn stops(n: usize, master: u32, links: u32) {
    use solidcraft_doc::progress::{Progress, watch};
    let linked = |j: usize, i: usize| links & (1 << (3 * j + i)) != 0;
    // Every file that records file `i`, through every level.
    let above = |i: usize| -> BTreeSet<usize> {
        let (mut above, mut todo) = (BTreeSet::new(), vec![i]);
        while let Some(at) = todo.pop() {
            todo.extend((1..at).filter(|&j| linked(j, at) && above.insert(j)));
        }
        above
    };
    let made = folder(&format!("stops-{master}-{links}"));
    let (_, paths) = levels(&made, master, links);
    let files: Vec<(PathBuf, Vec<u8>)> = paths.iter().chain([&made.join("master.sc")]).map(|p| (p.clone(), std::fs::read(p).unwrap())).collect();
    for (k, cancel) in (1..=3usize).flat_map(|k| [(k, false), (k, true)]) {
        let offered = (n + k).is_multiple_of(2);
        for (path, bytes) in &files {
            std::fs::write(path, bytes).unwrap();
        }
        let mut s = opened(&made.join("master.sc"));
        let before = disk(&paths);
        let seen = shown(&mut s, offered);
        assert_eq!(states(&seen), ["ready"; 3], "{seen}");
        let place = seen["files"].as_array().unwrap().iter().position(|r| r["path"] == json!(paths[k - 1])).unwrap();
        let done = match cancel {
            true => {
                super::CANCEL_AT.with(|c| c.set(Some(place + 1)));
                let done = watch(Arc::new(Progress::default()), || write_shown(&mut s, json!({}), &seen));
                super::CANCEL_AT.with(|c| c.set(None));
                done
            }
            false => {
                super::FAIL_SAVE.with(|f| *f.borrow_mut() = Some(format!("f{k}.sc")));
                let done = write_shown(&mut s, json!({}), &seen);
                super::FAIL_SAVE.with(|f| *f.borrow_mut() = None);
                done
            }
        };
        assert_eq!(done["committed"], true, "{done}");
        let state = |i: usize| row(&done, &format!("f{i}.sc"))["state"].as_str().unwrap().to_owned();
        let case = format!("master {master} links {links} f{k} cancel {cancel} offered {offered}: {done}");
        assert_eq!(state(k), if cancel { "cancelled" } else { "failed" }, "{case}");
        for i in above(k) {
            assert_eq!(row(&done, &format!("f{i}.sc"))["reason"], "child_not_written", "{case}");
        }
        for i in 1..=3usize {
            let saved = state(i) == "saved";
            assert_eq!(disk(&paths)[i - 1] != before[i - 1], saved, "f{i} on disk: {case}");
            let below: Vec<usize> = (i + 1..=3).filter(|&c| linked(i, c)).collect();
            if saved {
                assert!(below.iter().all(|&c| state(c) == "saved"), "f{i} records only files saved: {case}");
            } else if below.iter().any(|&c| state(c) == "saved") {
                let said = row(&done, &format!("f{i}.sc"))["detail"].as_str().unwrap_or_default().to_owned();
                assert!(said.contains(&format!("Update Links in `f{i}.sc` takes it in")), "{case}");
            }
            if !cancel && i != k && !above(k).contains(&i) {
                assert!(saved, "a file that does not record it is saved as planned: f{i}: {case}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(made);
}

/// Signature records that can't be read, added to the container at `path`: they are signature records.
fn sign(path: &Path) {
    let mut container = zip::ZipWriter::new_append(std::fs::File::options().read(true).write(true).open(path).unwrap()).unwrap();
    container.start_file("provenance/log.cbor", zip::write::SimpleFileOptions::default()).unwrap();
    container.finish().unwrap();
}

/// A design at `path` with `h` (`own`) and a box `h` tall, linking each of `to` as its component, passing `h` on where it says so.
fn owning(path: &Path, own: &str, to: &[(&Path, &str, Option<&str>)], bodies: bool) {
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "h", "expression": own}));
    run(&mut s, "solid.box", json!({"length": 10, "width": 20, "height": "h", "body_name": "Box"}));
    for (file, name, passes) in to {
        let p = match passes {
            Some(e) => json!({"path": file, "name": name, "parameter_expressions": {"h": e}}),
            None => json!({"path": file, "name": name}),
        };
        run(&mut s, "component.insert_design", p);
    }
    run(&mut s, "file.save", json!({"path": path, "linked_bodies": bodies}));
}

/// A reason of a file below stops exactly the files that record it. The master passes `h` to `a.sc` and `b.sc`, which both pass it to
/// the shared leaf `l.sc`; `a.sc` passes it to `x.sc`, which passes it to `y.sc`; the master passes it to `y.sc` too. A file that is
/// not written passes on what it holds. `x.sc` signed, open in a tab, asked two values (the master asks another), or unreadable (then
/// linked by `a.sc` with no value, the master passing it one): `x.sc` is left out for it, `y.sc` for `x.sc` (an unreadable file names
/// none, so it is written), and the others are written. `a.sc` signed: the shared leaf is left out naming it and its first cause;
/// `x.sc`, which `a.sc` passes what it holds, has nothing to write, and `y.sc` is asked two values; `b.sc` is written.
#[test]
fn a_reason_below_stops_exactly_what_records_the_file() {
    for case in ["signed", "tab", "conflict", "unreadable", "a signed"] {
        let dir = folder(&format!("stops-below-{}", case.replace(' ', "-")));
        let p = |n: &str| dir.join(n);
        save_part(&p("y.sc"), "h", "5 mm", &[]);
        owning(&p("x.sc"), "5 mm", &[(&p("y.sc"), "Y", Some("h"))], true);
        if case == "signed" {
            sign(&p("x.sc"));
        }
        save_part(&p("l.sc"), "h", "5 mm", &[]);
        let to_x = if case == "unreadable" { None } else { Some("h") };
        owning(&p("a.sc"), "5 mm", &[(&p("l.sc"), "L", Some("h")), (&p("x.sc"), "X", to_x)], true);
        if case == "a signed" {
            sign(&p("a.sc"));
        }
        owning(&p("b.sc"), "5 mm", &[(&p("l.sc"), "L", Some("h"))], true);
        let mut s = Session::default();
        run(&mut s, "parameters.add", json!({"name": "value", "expression": "11 mm"}));
        for name in ["a", "b"] {
            run(
                &mut s,
                "component.insert_design",
                json!({"path": p(&format!("{name}.sc")), "name": name.to_uppercase(), "parameter_expressions": {"h": "value"}}),
            );
        }
        run(&mut s, "component.insert_design", json!({"path": p("y.sc"), "name": "Y2", "parameter_expressions": {"h": "value"}}));
        match case {
            "conflict" => {
                run(&mut s, "component.insert_design", json!({"path": p("x.sc"), "name": "X2", "parameter_expressions": {"h": "value + 1 mm"}}))
            }
            "unreadable" => run(&mut s, "component.insert_design", json!({"path": p("x.sc"), "name": "X2", "parameter_expressions": {"h": "value"}})),
            _ => Value::Null,
        };
        run(&mut s, "file.save", json!({"path": p("master.sc")}));
        match case {
            "tab" => s.open_designs.set([p("x.sc").display().to_string()]),
            "unreadable" => std::fs::write(p("x.sc"), b"not a design").unwrap(),
            _ => {}
        }
        let names = ["a.sc", "b.sc", "l.sc", "x.sc", "y.sc"];
        let before = disk(&names.map(&p));
        let done = write(&mut s, json!({}));
        let said = |file: &str| {
            let r = row(&done, file);
            (r["state"].as_str().unwrap_or_default().to_owned(), r["reason"].as_str().unwrap_or_default().to_owned())
        };
        let saved = |_: &str| (String::from("saved"), String::new());
        let out = |reason: &str| (String::from("left_out"), reason.to_owned());
        let expected: Vec<(&str, (String, String))> = match case {
            "signed" | "tab" | "conflict" => {
                let own = match case {
                    "signed" => "signed",
                    "tab" => "open_in_tab",
                    _ => "conflict",
                };
                vec![("a.sc", saved("a")), ("b.sc", saved("b")), ("l.sc", saved("l")), ("x.sc", out(own)), ("y.sc", out("owner_not_written"))]
            }
            "unreadable" => vec![("a.sc", saved("a")), ("b.sc", saved("b")), ("l.sc", saved("l")), ("x.sc", out("unreadable")), ("y.sc", saved("y"))],
            _ => vec![
                ("a.sc", out("signed")),
                ("b.sc", saved("b")),
                ("l.sc", out("owner_not_written")),
                ("x.sc", (String::from("unchanged"), String::new())),
                ("y.sc", out("conflict")),
            ],
        };
        for (file, want) in &expected {
            assert_eq!(&said(file), want, "{case} {file}: {done}");
        }
        assert_eq!(done["files"].as_array().unwrap().len(), expected.len(), "{case}: {done}");
        for (k, name) in names.iter().enumerate() {
            let written = expected.iter().any(|(f, (state, _))| f == name && state == "saved");
            assert_eq!(disk(&names.map(&p))[k] != before[k], written, "{case} {name} on disk");
        }
        let (file, said) = match case {
            "a signed" => ("l.sc", "`a.sc`, which links it, is not written: `a.sc`: signed design: not written yet"),
            "signed" => ("y.sc", "`x.sc`, which links it, is not written: `x.sc`: signed design: not written yet"),
            _ => ("", ""),
        };
        if !file.is_empty() {
            assert_eq!(row(&done, file)["detail"], said, "{done}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A file that only records a file written is written holding it as it is saved, whether it kept that file's bodies or was saved
/// without them: its link records the new bytes and its bodies are the new ones, as are the master's of it. One whose other link,
/// saved without bodies, leads to a file that changed since is left out (reading it back would take in that change unasked), and so is
/// the file it records; its bytes are as they were.
#[test]
fn an_owner_is_saved_holding_its_child_as_the_child_is_saved() {
    for case in ["kept", "lean", "changed beside"] {
        let dir = folder(&format!("holding-{}", case.replace(' ', "-")));
        let p = |n: &str| dir.join(n);
        save_part(&p("c.sc"), "h", "5 mm", &[]);
        save_part(&p("other.sc"), "h", "5 mm", &[]);
        let lean = case != "kept";
        // `a.sc` links the child with no value of its own, and another part.
        let mut a = Session::default();
        run(&mut a, "component.insert_design", json!({"path": p("c.sc"), "name": "C"}));
        run(&mut a, "component.insert_design", json!({"path": p("other.sc"), "name": "Other"}));
        run(&mut a, "file.save", json!({"path": p("a.sc"), "linked_bodies": !lean}));
        let mut s = Session::default();
        run(&mut s, "parameters.add", json!({"name": "value", "expression": "11 mm"}));
        run(&mut s, "component.insert_design", json!({"path": p("c.sc"), "name": "C", "parameter_expressions": {"h": "value"}}));
        run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A"}));
        run(&mut s, "file.save", json!({"path": p("master.sc")}));
        if case == "changed beside" {
            save_part(&p("other.sc"), "h", "7 mm", &[]);
        }
        let a_before = std::fs::read(p("a.sc")).unwrap();
        let done = write(&mut s, json!({}));
        if case == "changed beside" {
            let r = row(&done, "a.sc");
            assert_eq!(r["reason"], "does_not_rebuild", "{done}");
            assert!(r["detail"].as_str().is_some_and(|d| d.contains("Update Links")), "{r}");
            assert_eq!(row(&done, "c.sc")["reason"], "owner_not_written", "{done}");
            assert_eq!(std::fs::read(p("a.sc")).unwrap(), a_before, "untouched");
        } else {
            assert_eq!(states(&done), ["saved", "saved"], "{done}");
            let holder = opened(&p("a.sc"));
            let inner = holder.doc.links.values().find(|l| l.path.ends_with("c.sc")).unwrap();
            assert!(super::super::link_holds(inner, &std::fs::read(p("c.sc")).unwrap()), "{case}: it records the child as saved");
            let tops = heights(&holder);
            assert!(
                tops.iter().any(|t| (t - 11.0).abs() < 1e-6) && tops.iter().all(|t| (t - 5.0).abs() < 1e-6 || (t - 11.0).abs() < 1e-6),
                "{case}: {tops:?}"
            );
            assert!(super::super::link_holds(link(&s, "a.sc"), &std::fs::read(p("a.sc")).unwrap()), "the master records it");
            assert_eq!(
                heights(&s).iter().filter(|t| (*t - 11.0).abs() < 1e-6).count(),
                2,
                "{case}: the master's copies of the child: {:?}",
                heights(&s)
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A part at `path` whose `Enable` (1) switches, by a rule, what the member asks of it: `bodies`, a second body; `faces`, a hole;
/// `own mesh`, its mesh body; `mesh`, nothing (a plain box).
fn switching(path: &Path, member: &str) {
    let mut p = Session::default();
    run(&mut p, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
    run(&mut p, "solid.box", json!({"length": 10, "width": 10, "height": 10, "body_name": "Cube"}));
    let switched = match member {
        "bodies" => {
            Some(run(&mut p, "solid.box", json!({"length": 4, "width": 4, "height": 4, "corner": [20, 0, 0], "body_name": "Boss", "name": "Boss"})))
        }
        "faces" => Some(run(&mut p, "solid.hole", json!({"position": [5, 5, 10], "diameter": 4, "name": "Hole"}))),
        "own mesh" => {
            user_mesh(&mut p, 0);
            Some(Value::Null)
        }
        _ => None,
    };
    if switched.is_some() {
        let feature = p.doc.features.last().map_or(0, |f| f.id);
        let name = p.doc.features.last().map(|f| f.name.clone()).unwrap();
        run(&mut p, "config.configure", json!({"params": ["Enable"], "features": [name]}));
        let rule = json!({"id": "off", "name": "off", "enabled": true,
            "condition": {"type": "parameter", "parameter": "Enable", "operator": "eq", "expression": "0"},
            "effect": {"type": "drive_suppression", "feature": feature, "value": true}});
        run(&mut p, "config.rule", json!({"rule": rule}));
    }
    run(&mut p, "file.save", json!({"path": path}));
}

/// What a design holds that names the Import feature or the body of its link to `c.sc`, as `mark` gives it one: each kind of record in
/// a document that refers to a feature or a body by id or name and that a test can set here.
const MARKS: [&str; 8] = ["material", "look", "collision shape", "edgeless", "hidden", "timeline group", "suppression column", "rule"];

/// Gives `s` a record of the kind `mark` names on its link to `c.sc` (the one that passes nothing): its Import feature, or its body.
fn mark(s: &mut Session, mark: &str) {
    let link = s.doc.links.values().find(|l| l.path.ends_with("c.sc") && l.parameters.is_empty()).unwrap();
    let feature = s.doc.feature(link.feature).unwrap();
    let (id, name, body) = (feature.id, feature.name.clone(), feature.body_names[0].clone());
    match mark {
        "material" => drop(s.doc_mut().materials.insert(body, "Steel".into())),
        "look" => drop(run(s, "appearance.assign", json!({"bodies": [body], "appearance": "ABS - Yellow"}))),
        "collision shape" => drop(s.doc_mut().collision_shapes.insert(body, solidcraft_doc::CollisionShape::Mesh)),
        "edgeless" => drop(s.doc_mut().edgeless_bodies.insert(body)),
        "hidden" => s.doc_mut().visibility.hidden_bodies.push(body),
        "timeline group" => {
            let group_id = s.doc_mut().new_object_id().unwrap();
            let group = solidcraft_doc::TimelineGroup { id: group_id, name: "Held".into(), features: vec![id], ..Default::default() };
            s.doc_mut().timeline_groups.push(group);
        }
        "suppression column" => drop(run(s, "config.configure", json!({"features": [name]}))),
        _ => {
            run(s, "parameters.add", json!({"name": "Show", "expression": "1", "unit": ""}));
            run(s, "config.configure", json!({"params": ["Show"], "features": [name]}));
            let rule = json!({"id": "hide", "name": "hide", "enabled": true,
                "condition": {"type": "parameter", "parameter": "Show", "operator": "eq", "expression": "0"},
                "effect": {"type": "drive_suppression", "feature": id, "value": true}});
            run(s, "config.rule", json!({"rule": rule}));
        }
    }
}

/// The records of `doc` that `mark` can give.
fn marks(doc: &solidcraft_doc::Document) -> Value {
    json!([doc.materials, doc.appearances, doc.collision_shapes, doc.edgeless_bodies, doc.visibility, doc.timeline_groups, doc.configs])
}

/// For each kind of record a design holds that refers to the Import feature or the body of its link to a written file, a file that
/// records it and the open design: a file whose bodies only change shape is taken in, and so is one that gains a mesh body (a Mesh
/// Import made for the link removes nothing; the mesh is added after the designs read the file, and their records follow, as Update
/// Links leaves them), and the record is as it was; one whose number of bodies changes is left out, and the design is as it was.
#[test]
fn every_record_on_a_link_stays_or_its_file_is_left_out() {
    std::thread::scope(|scope| {
        let runs: Vec<_> =
            MARKS.iter().map(|&kind| std::thread::Builder::new().stack_size(16 << 20).spawn_scoped(scope, move || marked(kind)).unwrap()).collect();
        for run in runs {
            run.join().unwrap();
        }
    });
}

/// [`every_record_on_a_link_stays_or_its_file_is_left_out`] for one kind of record.
fn marked(kind: &str) {
    for (child, taken) in [("shape", true), ("gains mesh", true), ("bodies", false)] {
        for holder in ["a file", "this design"] {
            let dir = folder(&format!("marked-{}-{child}-{}", kind.replace(' ', "-"), holder.replace(' ', "-")));
            let p = |n: &str| dir.join(n);
            match child {
                "shape" | "gains mesh" => {
                    let mut part = Session::default();
                    run(&mut part, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
                    run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": "10 mm * (1 + Enable)", "body_name": "Cube"}));
                    run(&mut part, "file.save", json!({"path": p("c.sc")}));
                }
                _ => switching(&p("c.sc"), child),
            }
            let mut s = Session::default();
            run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
            if holder == "a file" {
                let mut a = Session::default();
                run(&mut a, "component.insert_design", json!({"path": p("c.sc"), "name": "C"}));
                mark(&mut a, kind);
                run(&mut a, "file.save", json!({"path": p("a.sc")}));
                run(&mut s, "component.insert_design", json!({"path": p("c.sc"), "name": "C", "parameter_expressions": {"Enable": "value"}}));
                run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A"}));
            } else {
                let mut a = Session::default();
                run(&mut a, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
                run(&mut a, "component.insert_design", json!({"path": p("c.sc"), "name": "C", "parameter_expressions": {"Enable": "Enable"}}));
                run(&mut a, "file.save", json!({"path": p("a.sc")}));
                run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A", "parameter_expressions": {"Enable": "value"}}));
                run(&mut s, "component.insert_design", json!({"path": p("c.sc"), "name": "Held"}));
                mark(&mut s, kind);
            }
            run(&mut s, "file.save", json!({"path": p("master.sc")}));
            if child == "gains mesh" {
                let mut c = opened(&p("c.sc"));
                user_mesh(&mut c, 0);
                run(&mut c, "file.save", json!({}));
                let mut a = opened(&p("a.sc"));
                record_now(&mut a, &p("c.sc"));
                run(&mut a, "file.save", json!({}));
                record_now(&mut s, &p("c.sc"));
                record_now(&mut s, &p("a.sc"));
            }
            let held = |s: &Session| match holder {
                "a file" => marks(&opened(&p("a.sc")).doc),
                _ => marks(&s.doc),
            };
            let (before, a_before) = (held(&s), std::fs::read(p("a.sc")).unwrap());
            let done = write(&mut s, json!({}));
            let case = format!("{kind} {child} {holder}: {done}");
            match taken {
                true => assert_eq!(row(&done, "c.sc")["state"], "saved", "{case}"),
                false => {
                    assert_eq!(row(&done, "c.sc")["reason"], "kept_bodies", "{case}");
                    if holder == "a file" {
                        assert_eq!(std::fs::read(p("a.sc")).unwrap(), a_before, "{case}");
                    }
                }
            }
            assert_eq!(held(&s), before, "the record is as it was: {case}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// A mesh `Scan` in the component `comp` of `s` brought in from `file` (another design's file of the same name as the linked one), its
/// one triangle at `x`.
fn pasted_mesh(s: &mut Session, comp: u64, file: &Path, x: f64) {
    let mesh = solidcraft_doc::MeshData {
        name: "Scan".into(),
        positions: vec![x, 0.0, 0.0, x + 1.0, 0.0, 0.0, x, 1.0, 0.0].into(),
        triangles: vec![0, 1, 2].into(),
        corner_normals: Vec::new().into(),
        fan_diagonals: Vec::new().into(),
        color: None,
    };
    let kind = solidcraft_doc::FeatureKind::MeshImport { file: file.display().to_string(), meshes: vec![mesh] };
    let id = s.doc_mut().add_feature(kind, Some("Pasted")).unwrap();
    s.doc_mut().feature_mut(id).unwrap().component = comp;
}

/// No Mesh Import that exists in a design that records a written file changes when it takes that file in. A mesh brought in from
/// `archive/part.sc` into the component linking `current/part.sc`, which gains a mesh of the same name: the file is left out, the
/// pasted mesh keeps its file and its vertices, in a file and in the open design. On the other side, a design that passes the value
/// that removes the file's mesh already holds its meshes as they will be (its drive took them): the file is written.
#[test]
fn a_mesh_in_a_design_is_never_changed_by_taking_a_file_in() {
    for holder in ["a file", "this design"] {
        let dir = folder(&format!("pasted-{}", holder.replace(' ', "-")));
        let p = |n: &str| dir.join(n);
        std::fs::create_dir_all(p("current")).unwrap();
        let (part, archive) = (p("current/part.sc"), p("archive/part.sc"));
        let mut c = Session::default();
        run(&mut c, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
        run(&mut c, "solid.box", json!({"length": 10, "width": 10, "height": "10 mm * (1 + Enable)", "body_name": "Cube"}));
        run(&mut c, "file.save", json!({"path": part}));
        let mut s = Session::default();
        run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
        run(&mut s, "component.insert_design", json!({"path": part, "name": "C", "parameter_expressions": {"Enable": "value"}}));
        let held = |s: &Session| s.doc.links.iter().find(|(_, l)| l.parameters.is_empty()).map(|(c, _)| *c).unwrap();
        if holder == "a file" {
            let mut a = Session::default();
            run(&mut a, "component.insert_design", json!({"path": part, "name": "Held"}));
            let comp = held(&a);
            pasted_mesh(&mut a, comp, &archive, 5.0);
            run(&mut a, "file.save", json!({"path": p("a.sc")}));
            run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A"}));
        } else {
            run(&mut s, "component.insert_design", json!({"path": part, "name": "Held"}));
            let comp = held(&s);
            pasted_mesh(&mut s, comp, &archive, 5.0);
        }
        run(&mut s, "file.save", json!({"path": p("master.sc")}));
        // The part gains a mesh of the same name after the designs read it; their records follow it.
        let mut c = opened(&part);
        user_mesh(&mut c, 0);
        run(&mut c, "file.save", json!({}));
        if holder == "a file" {
            let mut a = opened(&p("a.sc"));
            record_now(&mut a, &part);
            run(&mut a, "file.save", json!({}));
            record_now(&mut s, &p("a.sc"));
        }
        record_now(&mut s, &part);
        let pasted = |doc: &solidcraft_doc::Document| doc.features.iter().find(|f| f.name == "Pasted").map(|f| format!("{:?}", f.kind)).unwrap();
        let mine = |s: &Session| if holder == "a file" { pasted(&opened(&p("a.sc")).doc) } else { pasted(&s.doc) };
        let (before, part_before) = (mine(&s), std::fs::read(&part).unwrap());
        let done = write(&mut s, json!({}));
        let r = row(&done, "part.sc");
        assert_eq!(r["reason"], "kept_bodies", "{holder}: {done}");
        assert!(r["detail"].as_str().is_some_and(|d| d.contains("a mesh (Pasted)")), "{holder}: {r}");
        assert_eq!((mine(&s), std::fs::read(&part).unwrap()), (before, part_before), "{holder}: the pasted mesh and the part are as they were");
        let _ = std::fs::remove_dir_all(dir);
    }
    // A design that passes the value: its drive already took the part's meshes as they will be.
    for holder in ["a file", "this design"] {
        let dir = folder(&format!("passing-{}", holder.replace(' ', "-")));
        let p = |n: &str| dir.join(n);
        switching(&p("c.sc"), "own mesh");
        let mut s = Session::default();
        run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
        if holder == "a file" {
            let mut a = Session::default();
            run(&mut a, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
            run(&mut a, "component.insert_design", json!({"path": p("c.sc"), "name": "C", "parameter_expressions": {"Enable": "Enable"}}));
            run(&mut a, "file.save", json!({"path": p("a.sc")}));
            run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A", "parameter_expressions": {"Enable": "value"}}));
        } else {
            run(&mut s, "component.insert_design", json!({"path": p("c.sc"), "name": "C", "parameter_expressions": {"Enable": "value"}}));
        }
        run(&mut s, "file.save", json!({"path": p("master.sc")}));
        let done = write(&mut s, json!({}));
        assert_eq!(row(&done, "c.sc")["state"], "saved", "{holder}: {done}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The bytes of a file written, read back, are the design compared. `a.sc`, saved without its linked bodies, records `current/c.sc`,
/// which this write writes, and links `current/b.sc`, in whose component a mesh brought in from `archive/b.sc` sits (kept in the file,
/// as `b.sc` could not be reached when `a.sc` was saved). Saving `a.sc` without linked bodies again would empty that mesh: `a.sc` is
/// left out, and with it `c.sc`, and `a.sc` is byte for byte as it was; in JSON and in a container. Without the pasted mesh, `a.sc`
/// is written.
#[test]
fn the_bytes_written_read_back_are_the_design_compared() {
    for (format, pasted) in [("json", true), ("container", true), ("json", false), ("container", false)] {
        let dir = folder(&format!("lean-bytes-{format}-{pasted}"));
        let p = |n: &str| dir.join(n);
        std::fs::create_dir_all(p("current")).unwrap();
        let (c, b, a) = (p("current/c.sc"), p("current/b.sc"), p("a.sc"));
        let mut part = Session::default();
        run(&mut part, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
        run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": "10 mm * (1 + Enable)", "body_name": "Cube"}));
        run(&mut part, "file.save", json!({"path": c}));
        save_part(&b, "h", "5 mm", &[]);
        let mut owner = Session::default();
        run(&mut owner, "component.insert_design", json!({"path": c, "name": "C"}));
        run(&mut owner, "component.insert_design", json!({"path": b, "name": "B"}));
        if pasted {
            let comp = owner.doc.links.iter().find(|(_, l)| l.path.ends_with("b.sc")).map(|(c, _)| *c).unwrap();
            pasted_mesh(&mut owner, comp, &p("archive/b.sc"), 5.0);
        }
        // `b.sc` can't be reached while `a.sc` is saved without its linked bodies: its bodies and the mesh stay in the file.
        let away = p("b.away");
        std::fs::rename(&b, &away).unwrap();
        run(&mut owner, "file.save", json!({"path": a, "linked_bodies": false, "format": format}));
        std::fs::rename(&away, &b).unwrap();
        let mut s = Session::default();
        run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
        run(&mut s, "component.insert_design", json!({"path": c, "name": "C", "parameter_expressions": {"Enable": "value"}}));
        run(&mut s, "component.insert_design", json!({"path": a, "name": "A"}));
        run(&mut s, "file.save", json!({"path": p("master.sc")}));
        let before = std::fs::read(&a).unwrap();
        let done = write(&mut s, json!({}));
        let r = row(&done, "a.sc");
        match pasted {
            true => {
                assert_eq!(r["reason"], "does_not_rebuild", "{format}: {done}");
                let said = "its save without linked bodies would leave out a mesh (Pasted)";
                assert_eq!(r["detail"].as_str(), Some(said), "{format}: {r}");
                assert_eq!(row(&done, "c.sc")["reason"], "owner_not_written", "{format}: {done}");
                assert_eq!(std::fs::read(&a).unwrap(), before, "{format}: a.sc is as it was");
            }
            false => assert_eq!(states(&done), ["saved", "saved"], "{format}: {done}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A link's feature counts only when the document says it is that link's Import (an Import in the link's own component), and of it only
/// its geometry may differ. `a.sc`, saved without its linked bodies, records `current/c.sc`, which this write writes, and links
/// `current/b.sc` by a stale feature id, naming a mesh in `a.sc` or an Import of another component (kept in the file, as `b.sc` could
/// not be reached when `a.sc` was saved): saving `a.sc` would empty it, so `a.sc` and `c.sc` are left out and both files are byte for
/// byte as they were, in JSON and in a container; and so when the stale id of a third link names the Import of `b.sc`, kept in the file as
/// `b.sc` can't be reached. Two links naming one Import of a written file: it is nobody's, so the file is left out. And a design whose
/// Import of a written file has another source name than the file's bodies give: taking them in would change that field too, so the
/// file is left out.
#[test]
fn a_links_import_is_what_the_document_says_and_only_its_geometry_may_differ() {
    let cases = [("mesh", "json"), ("mesh", "container"), ("import", "json"), ("import", "container"), ("kept", "json"), ("kept", "container")];
    for (stale, format) in cases {
        let dir = folder(&format!("stale-{stale}-{format}"));
        let p = |n: &str| dir.join(n);
        std::fs::create_dir_all(p("current")).unwrap();
        let (c, b, a) = (p("current/c.sc"), p("current/b.sc"), p("a.sc"));
        let mut part = Session::default();
        run(&mut part, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
        run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": "10 mm * (1 + Enable)", "body_name": "Cube"}));
        run(&mut part, "file.save", json!({"path": c}));
        save_part(&b, "h", "5 mm", &[]);
        save_part(&p("current/d.sc"), "h", "5 mm", &[]);
        let mut owner = Session::default();
        run(&mut owner, "component.insert_design", json!({"path": c, "name": "C"}));
        run(&mut owner, "component.insert_design", json!({"path": b, "name": "B"}));
        run(&mut owner, "component.insert_design", json!({"path": p("current/d.sc"), "name": "D"}));
        let link_of = |owner: &Session, file: &str| owner.doc.links.iter().find(|(_, l)| l.path.ends_with(file)).map(|(c, _)| *c).unwrap();
        let comp = link_of(&owner, "b.sc");
        // The link whose id goes stale: `b.sc`'s, or for `kept`, `d.sc`'s, naming `b.sc`'s Import, which keeps its bodies (its file away).
        let stale_link = if stale == "kept" { link_of(&owner, "d.sc") } else { comp };
        let named = match stale {
            "mesh" => {
                user_mesh(&mut owner, comp);
                owner.doc.features.last().unwrap().id
            }
            "kept" => owner.doc.links[&comp].feature,
            _ => {
                // A copy of `b.sc`'s bodies in the design itself, not linked.
                let kind = owner.doc.feature(owner.doc.links[&comp].feature).unwrap().kind.clone();
                owner.doc_mut().add_feature(kind, Some("Kept")).unwrap()
            }
        };
        // `b.sc` and `d.sc` can't be reached while `a.sc` is saved without its linked bodies: their bodies stay in the file.
        let (away, d_away) = (p("b.away"), p("d.away"));
        std::fs::rename(&b, &away).unwrap();
        std::fs::rename(p("current/d.sc"), &d_away).unwrap();
        run(&mut owner, "file.save", json!({"path": a, "linked_bodies": false, "format": format}));
        std::fs::rename(&d_away, p("current/d.sc")).unwrap();
        if stale != "kept" {
            std::fs::rename(&away, &b).unwrap();
        }
        // The link's feature id goes stale in the file, naming that feature.
        edit_saved(&a, |doc| doc["links"][stale_link.to_string()]["feature"] = json!(named));
        let mut s = Session::default();
        run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
        run(&mut s, "component.insert_design", json!({"path": c, "name": "C", "parameter_expressions": {"Enable": "value"}}));
        run(&mut s, "component.insert_design", json!({"path": a, "name": "A"}));
        run(&mut s, "file.save", json!({"path": p("master.sc")}));
        let before = disk(&[a.clone(), c.clone()]);
        let done = write(&mut s, json!({}));
        let case = format!("{stale} {format}: {done}");
        assert_eq!(row(&done, "a.sc")["reason"], "does_not_rebuild", "{case}");
        assert_eq!(row(&done, "c.sc")["reason"], "owner_not_written", "{case}");
        assert_eq!(disk(&[a.clone(), c.clone()]), before, "{case}");
        let _ = std::fs::remove_dir_all(dir);
    }
    // Two links naming one Import: it is nobody's, and the taking changes it.
    let dir = folder("named-twice");
    let p = |n: &str| dir.join(n);
    let (c, d) = (p("c.sc"), p("d.sc"));
    let mut part = Session::default();
    run(&mut part, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
    run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": "10 mm * (1 + Enable)", "body_name": "Cube"}));
    run(&mut part, "file.save", json!({"path": c}));
    save_part(&d, "h", "5 mm", &[]);
    let mut owner = Session::default();
    run(&mut owner, "component.insert_design", json!({"path": c, "name": "C"}));
    run(&mut owner, "component.insert_design", json!({"path": d, "name": "D"}));
    let feature = owner.doc.links.values().find(|l| l.path.ends_with("c.sc")).unwrap().feature;
    owner.doc_mut().links.values_mut().filter(|l| l.path.ends_with("d.sc")).for_each(|l| l.feature = feature);
    run(&mut owner, "file.save", json!({"path": p("a.sc")}));
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
    run(&mut s, "component.insert_design", json!({"path": c, "name": "C", "parameter_expressions": {"Enable": "value"}}));
    run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A"}));
    run(&mut s, "file.save", json!({"path": p("master.sc")}));
    let before = disk(&[p("a.sc"), c.clone()]);
    let done = write(&mut s, json!({}));
    assert_eq!(row(&done, "c.sc")["reason"], "kept_bodies", "{done}");
    assert_eq!(disk(&[p("a.sc"), c.clone()]), before, "{done}");
    let _ = std::fs::remove_dir_all(dir);
    // Another field of the link's Import than its geometry, changed by the taking.
    let dir = folder("import-field");
    let p = |n: &str| dir.join(n);
    let c = p("c.sc");
    let mut part = Session::default();
    run(&mut part, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
    run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": "10 mm * (1 + Enable)", "body_name": "Cube"}));
    run(&mut part, "file.save", json!({"path": c}));
    let mut owner = Session::default();
    run(&mut owner, "component.insert_design", json!({"path": c, "name": "C"}));
    let id = owner.doc.links.values().next().unwrap().feature;
    if let Some(solidcraft_doc::FeatureKind::Import { file, .. }) = owner.doc_mut().feature_mut(id).map(|f| &mut f.kind) {
        *file = "renamed.sc".into();
    }
    run(&mut owner, "file.save", json!({"path": p("a.sc")}));
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
    run(&mut s, "component.insert_design", json!({"path": c, "name": "C", "parameter_expressions": {"Enable": "value"}}));
    run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A"}));
    run(&mut s, "file.save", json!({"path": p("master.sc")}));
    let before = disk(&[p("a.sc"), c.clone()]);
    let done = write(&mut s, json!({}));
    assert_eq!(row(&done, "c.sc")["reason"], "kept_bodies", "{done}");
    assert_eq!(disk(&[p("a.sc"), c]), before, "{done}");
    let _ = std::fs::remove_dir_all(dir);
}

/// The design file at `path` with its document edited by `edit`, in its own format: a container keeps its other parts as they are.
fn edit_saved(path: &Path, edit: impl FnOnce(&mut Value)) {
    let bytes = std::fs::read(path).unwrap();
    if !solidcraft_io::is_design_container(&bytes) {
        let mut doc: Value = serde_json::from_slice(&bytes).unwrap();
        edit(&mut doc);
        std::fs::write(path, serde_json::to_vec(&doc).unwrap()).unwrap();
        return;
    }
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut edit = Some(edit);
    for i in 0..zip.len() {
        let mut part = zip.by_index(i).unwrap();
        let name = part.name().unwrap().into_owned();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut part, &mut data).unwrap();
        if name == "document.json" {
            let mut doc: Value = serde_json::from_slice(&data).unwrap();
            (edit.take().unwrap())(&mut doc);
            data = serde_json::to_vec(&doc).unwrap();
        }
        out.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut out, &data).unwrap();
    }
    assert!(edit.is_none(), "the container holds its document");
    std::fs::write(path, out.finish().unwrap().into_inner()).unwrap();
}

/// In `s`, the mesh feature of its link to `c.sc` (the link's own) suppressed by a rule on `Show` (1), with a configuration column.
fn ruled_mesh(s: &mut Session) {
    let own = |f: &&solidcraft_doc::Feature| matches!(&f.kind, solidcraft_doc::FeatureKind::MeshImport { file, .. } if file.ends_with("c.sc"));
    let (id, name) = s.doc.features.iter().find(own).map(|f| (f.id, f.name.clone())).unwrap();
    run(s, "parameters.add", json!({"name": "Show", "expression": "1", "unit": ""}));
    run(s, "config.configure", json!({"params": ["Show"], "features": [name]}));
    let rule = json!({"id": "hide", "name": "hide", "enabled": true,
        "condition": {"type": "parameter", "parameter": "Show", "operator": "eq", "expression": "0"},
        "effect": {"type": "drive_suppression", "feature": id, "value": true}});
    run(s, "config.rule", json!({"rule": rule}));
}

/// A mesh of the user's in the component `comp` of `s`, beside the link's own bodies.
fn user_mesh(s: &mut Session, comp: u64) {
    let mesh = solidcraft_doc::MeshData {
        name: "Scan".into(),
        positions: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0].into(),
        triangles: vec![0, 1, 2].into(),
        corner_normals: Vec::new().into(),
        fan_diagonals: Vec::new().into(),
        color: None,
    };
    let id = s.doc_mut().add_feature(solidcraft_doc::FeatureKind::MeshImport { file: "scan.stl".into(), meshes: vec![mesh] }, Some("Scan")).unwrap();
    s.doc_mut().feature_mut(id).unwrap().component = comp;
}

/// Taking a written file in changes nothing in a design that records it but that link's bodies and its record; where it would, the
/// file is left out, naming that design and what would change, and every file and the open design are as they were. For each member
/// of what the drive's way of taking bodies changes besides them (the bodies' number, with what follows their names; the faces'
/// names; the link's own mesh feature, which a rule and a configuration column refer to,
/// removed with the file's last mesh), in a file that records the file and in the open design. Each is found by comparing the design
/// with what it was. A mesh of the user's in the component isn't one: the file is written, and the mesh kept.
#[test]
fn a_design_that_would_change_more_than_its_links_bodies_leaves_its_file_out() {
    let members =
        [("bodies", "the names of the bodies of"), ("faces", "the names of the faces of"), ("mesh", "Scan"), ("own mesh", "which would be removed")];
    for (member, said) in members {
        for holder in ["a file", "this design"] {
            let dir = folder(&format!("beyond-{member}-{}", holder.replace(' ', "-")));
            let p = |n: &str| dir.join(n);
            switching(&p("c.sc"), member);
            let mut s = Session::default();
            run(&mut s, "parameters.add", json!({"name": "value", "expression": "0", "unit": ""}));
            if holder == "a file" {
                // `a.sc` holds the part as it is, with no value of its own; the master writes the value into the part.
                let mut a = Session::default();
                run(&mut a, "component.insert_design", json!({"path": p("c.sc"), "name": "C"}));
                match member {
                    "mesh" => {
                        let comp = *a.doc.links.keys().next().unwrap();
                        user_mesh(&mut a, comp);
                    }
                    "own mesh" => ruled_mesh(&mut a),
                    _ => {}
                }
                run(&mut a, "file.save", json!({"path": p("a.sc")}));
                run(&mut s, "component.insert_design", json!({"path": p("c.sc"), "name": "C", "parameter_expressions": {"Enable": "value"}}));
                run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A"}));
            } else {
                // `a.sc` writes the value into the part; this design holds the part as it is.
                let mut a = Session::default();
                run(&mut a, "parameters.add", json!({"name": "Enable", "expression": "1", "unit": ""}));
                run(&mut a, "component.insert_design", json!({"path": p("c.sc"), "name": "C", "parameter_expressions": {"Enable": "Enable"}}));
                run(&mut a, "file.save", json!({"path": p("a.sc")}));
                run(&mut s, "component.insert_design", json!({"path": p("a.sc"), "name": "A", "parameter_expressions": {"Enable": "value"}}));
                run(&mut s, "component.insert_design", json!({"path": p("c.sc"), "name": "Held"}));
                match member {
                    "mesh" => {
                        let comp = s.doc.links.iter().find(|(_, l)| l.parameters.is_empty() && l.path.ends_with("c.sc")).map(|(c, _)| *c).unwrap();
                        user_mesh(&mut s, comp);
                    }
                    "own mesh" => ruled_mesh(&mut s),
                    _ => {}
                }
            }
            run(&mut s, "file.save", json!({"path": p("master.sc")}));
            let before = disk(&[p("c.sc"), p("a.sc")]);
            let records: Vec<_> = s.doc.links.values().map(|l| l.file_sha256.clone()).collect();
            let tables = |s: &Session| {
                (s.doc.configs.rules.len(), s.doc.configs.columns.len(), s.doc.configs.rows.iter().map(|r| r.cells.len()).sum::<usize>())
            };
            let configured = tables(&s);
            let done = write(&mut s, json!({}));
            if member == "mesh" {
                // A mesh of the user's in the component is not the link's: taking the part's new bodies keeps it, so the
                // file is written and the mesh is as it was.
                assert_eq!(row(&done, "c.sc")["state"], "saved", "{holder}: {done}");
                let scans = |s: &Session| {
                    let scan = |f: &&solidcraft_doc::Feature| matches!(&f.kind, solidcraft_doc::FeatureKind::MeshImport { file, meshes } if file == "scan.stl" && meshes.len() == 1);
                    s.doc.features.iter().filter(scan).count()
                };
                let kept = if holder == "a file" { scans(&opened(&p("a.sc"))) } else { scans(&s) };
                assert_eq!(kept, 1, "{holder}: the user's mesh is kept: {done}");
                let _ = std::fs::remove_dir_all(dir);
                continue;
            }
            let r = row(&done, "c.sc");
            let who = if holder == "a file" { "`a.sc`" } else { "this design" };
            assert_eq!(r["reason"], "kept_bodies", "{member} {holder}: {done}");
            let detail = r["detail"].as_str().unwrap_or_default();
            assert!(detail.starts_with(&format!("{who} can't hold it as it is saved")) && detail.contains(said), "{member} {holder}: {detail}");
            let after = disk(&[p("c.sc"), p("a.sc")]);
            assert_eq!(after[0], before[0], "{member} {holder}: the part is as it was");
            if holder == "a file" {
                assert_eq!(after[1], before[1], "{member}: the file holding it is as it was");
            }
            let now: Vec<_> = s.doc.links.values().map(|l| l.file_sha256.clone()).collect();
            let c = s.doc.links.values().position(|l| l.path.ends_with("c.sc")).unwrap();
            assert_eq!(now[c], records[c], "{member} {holder}: this design's record of the part is as it was");
            assert_eq!(tables(&s), configured, "{member} {holder}: this design's rules and configuration are as they were");
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// A file is one node by its real path, whoever refuses a name of it: `a.sc` may not read `p.sc` (as a server allowed from one design
/// and not another), while `c.sc`, below `b.sc`, may. In either order of reaching it, `p.sc` has one row, left out for the refusal,
/// and the preview ends.
#[test]
fn one_file_is_one_node_whatever_refuses_a_name_of_it() {
    for a_first in [true, false] {
        let dir = folder(&format!("one-node-{a_first}"));
        let p = |n: &str| dir.join(n);
        save_part(&p("p.sc"), "h", "5 mm", &[]);
        linking(&p("a.sc"), "5 mm", &p("p.sc"), true);
        linking(&p("c.sc"), "5 mm", &p("p.sc"), true);
        linking(&p("b.sc"), "5 mm", &p("c.sc"), true);
        let order = if a_first { [("b.sc", "B"), ("a.sc", "A")] } else { [("a.sc", "A"), ("b.sc", "B")] };
        let s = master(&dir, &order.map(|(f, n)| (p(f), n)).each_ref().map(|(f, n)| (f.as_path(), *n)), "11 mm");
        // On a thread of its own, which has to answer within a minute, with the refusal there.
        let mut copy = s.scratch();
        copy.path.clone_from(&s.path);
        let (tx, rx) = std::sync::mpsc::channel();
        let caller = Caller::current();
        std::thread::spawn(move || {
            super::REFUSE.with(|r| *r.borrow_mut() = Some(("a.sc".into(), "p.sc".into())));
            tx.send(copy.preview_link_values(&caller, &json!({}), &[]).map(|(reply, _)| reply).map_err(|e| e.to_string()))
        });
        let reply = rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the preview ended").unwrap();
        let rows: Vec<&str> = reply["files"].as_array().unwrap().iter().filter_map(|r| r["path"].as_str()).filter(|f| f.ends_with("p.sc")).collect();
        assert_eq!(rows.len(), 1, "{a_first}: {reply}");
        let r = row(&reply, "p.sc");
        assert_eq!((&r["reason"], &r["detail"]), (&json!("unreadable"), &json!("a test's refusal")), "{a_first}: {reply}");
        assert_eq!(r["placements"].as_array().unwrap().len(), 2, "{a_first}: {r}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Every file a prepare reads at any level, and a STEP file a file below links, makes an offered plan stale when it changes, and a write
/// of the preview then writes nothing. A backup a design two levels down links leaves the file out. A chain of links at the drive's
/// limit is written; one level deeper, the file at its end is left out with the limit's words.
#[test]
fn files_below_make_a_plan_stale_name_backups_and_end_at_the_limit() {
    let dir = folder("below-members");
    let p = |n: &str| dir.join(n);
    save_part(&p("leaf.sc"), "h", "5 mm", &[]);
    save_part(&p("aside.sc"), "h", "5 mm", &[]);
    // `low.sc` keeps a STEP link to `aside.step`, saved without its bodies.
    let mut block = Session::default();
    run(&mut block, "solid.box", json!({"length": 10, "width": 10, "height": 10, "corner": [100, 0, 0]}));
    run(&mut block, "file.export", json!({"path": p("aside.step")}));
    owning(&p("low.sc"), "6 mm", &[(&p("leaf.sc"), "Leaf", Some("h"))], true);
    let mut low = opened(&p("low.sc"));
    run(&mut low, "file.insert_step", json!({"path": p("aside.step")}));
    run(&mut low, "file.save", json!({"linked_bodies": false}));
    owning(&p("mid.sc"), "7 mm", &[(&p("low.sc"), "Low", Some("h"))], true);
    let mut s = master(&dir, &[(&p("mid.sc"), "Mid")], "11 mm");
    for (what, changed) in [("the leaf", p("leaf.sc")), ("a STEP file below", p("aside.step"))] {
        let seen = shown(&mut s, true);
        assert_eq!(states(&seen), ["ready"; 3], "{seen}");
        let kept = std::fs::read(&changed).unwrap();
        std::fs::write(&changed, [kept.as_slice(), b"\n"].concat()).unwrap();
        let stale = write_shown(&mut s, json!({}), &seen);
        assert_eq!(stale["committed"], false, "{what}: {stale}");
        std::fs::write(&changed, kept).unwrap();
    }
    // The leaf's backup is a file a design two levels down links: the leaf is left out, naming it.
    let mut lower = opened(&p("low.sc"));
    run(&mut lower, "component.insert_design", json!({"path": p("aside.sc"), "name": "Bak"}));
    lower.doc_mut().links.values_mut().filter(|l| l.path.ends_with("aside.sc")).for_each(|l| l.path = "leaf.sc.bak".into());
    run(&mut lower, "file.save", json!({}));
    std::fs::copy(p("aside.sc"), p("leaf.sc.bak")).unwrap();
    let mut middle = opened(&p("mid.sc"));
    record_now(&mut middle, &p("low.sc"));
    run(&mut middle, "file.save", json!({}));
    record_now(&mut s, &p("mid.sc"));
    let r = row(&preview(&mut s, json!({})), "leaf.sc").clone();
    assert_eq!((&r["reason"], r["detail"].as_str()), (&json!("open_in_tab"), Some("its backup `leaf.sc.bak` is a file `low.sc` links")), "{r}");
    let _ = std::fs::remove_dir_all(&dir);
    // A chain: the master links the end directly, passing it a value, and through a chain of links that pass nothing.
    for (deep, written) in [(super::MAX_DEPTH - 1, true), (super::MAX_DEPTH, false)] {
        let dir = folder(&format!("chain-{deep}"));
        let end = dir.join("end.sc");
        save_part(&end, "h", "5 mm", &[]);
        let mut below = end.clone();
        for k in (1..=deep).rev() {
            let file = dir.join(format!("c{k}.sc"));
            owning(&file, "5 mm", &[(&below, "Next", None)], true);
            below = file;
        }
        let mut s = Session::default();
        run(&mut s, "parameters.add", json!({"name": "value", "expression": "11 mm"}));
        run(&mut s, "component.insert_design", json!({"path": end, "name": "End", "parameter_expressions": {"h": "value"}}));
        run(&mut s, "component.insert_design", json!({"path": below, "name": "Chain"}));
        run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
        let reply = preview(&mut s, json!({}));
        let r = row(&reply, "end.sc");
        match written {
            true => assert_eq!(r["state"], "ready", "{deep}: {r}"),
            false => {
                assert_eq!(r["reason"], "kept_bodies", "{r}");
                assert!(r["detail"].as_str().is_some_and(|d| d.contains(&format!("more than {} deep", super::MAX_DEPTH))), "{r}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A file whose own link, or its own drawing, names its backup is left out, as one whose backup this design links is: its save would
/// replace that file. The backup is as it was.
#[test]
fn a_file_whose_own_link_names_its_backup_is_left_out() {
    let dir = folder("own-backup");
    let (mid, leaf) = (dir.join("mid.sc"), dir.join("leaf.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    for how in ["link", "drawing"] {
        linking(&mid, "7 mm", &leaf, true);
        let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
        let mut part = opened(&mid);
        match how {
            "link" => part.doc_mut().links.values_mut().for_each(|l| l.path = "mid.sc.bak".into()),
            _ => {
                run(&mut part, "drawing.create", json!({}));
                Arc::make_mut(&mut part.doc_mut().drawings[0]).sources[0].path = Some("mid.sc.bak".into());
            }
        }
        run(&mut part, "file.save", json!({}));
        std::fs::copy(&leaf, backup(&mid)).unwrap();
        record_now(&mut s, &mid);
        let kept = std::fs::read(backup(&mid)).unwrap();
        let done = write(&mut s, json!({}));
        let r = row(&done, "mid.sc");
        assert_eq!((&r["reason"], r["detail"].as_str()), (&json!("open_in_tab"), Some("its backup `mid.sc.bak` is a file it links itself")));
        assert_eq!(std::fs::read(backup(&mid)).unwrap(), kept, "{how}: the backup is as it was");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A file whose backup another file this design passes values to links, or shows in a drawing, is left out with a text naming that
/// file, without and with an offered plan; so it is when that other file is itself left out (outside the selection, or not following a
/// backup it links). The backup is as it was.
#[test]
fn a_file_whose_backup_another_files_link_names_is_left_out() {
    if !alone("a_file_whose_backup_another_files_link_names_is_left_out") {
        return;
    }
    let dir = folder("sibling-backup");
    let (a, b, leaf) = (dir.join("a.sc"), dir.join("b.sc"), dir.join("leaf.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    let all = json!({});
    let cases = [("link", false, &all), ("link", true, &all), ("drawing", false, &all), ("drawing", true, &all)];
    for (how, offered, asked) in cases.into_iter().chain([("link", false, &json!({"files": [&a]}))]) {
        save_part(&a, "h", "5 mm", &[]);
        linking(&b, "7 mm", &leaf, true);
        let mut s = master(&dir, &[(&a, "A"), (&b, "B")], "11 mm");
        let mut part = opened(&b);
        match how {
            "link" => part.doc_mut().links.values_mut().for_each(|l| l.path = "a.sc.bak".into()),
            _ => {
                run(&mut part, "drawing.create", json!({}));
                Arc::make_mut(&mut part.doc_mut().drawings[0]).sources[0].path = Some("a.sc.bak".into());
            }
        }
        run(&mut part, "file.save", json!({}));
        std::fs::copy(&leaf, backup(&a)).unwrap();
        record_now(&mut s, &b);
        let kept = std::fs::read(backup(&a)).unwrap();
        let seen = match offered {
            true => shown(&mut s, true),
            false => preview(&mut s, asked.clone()),
        };
        let done = write_shown(&mut s, asked.clone(), &seen);
        let r = row(&done, "a.sc");
        let said = (&r["reason"], r["detail"].as_str());
        assert_eq!(said, (&json!("open_in_tab"), Some("its backup `a.sc.bak` is a file `b.sc` links")), "{how} {asked}: {done}");
        assert_eq!(std::fs::read(backup(&a)).unwrap(), kept, "{how}: the backup is as it was");
        // The file that names it: one linking a backup can't follow it (not a design); one drawing it is written; one outside the
        // selection is left out for that. Its names count whatever its row.
        let other = row(&done, "b.sc");
        let ends = match (how, asked == &all) {
            (_, false) => (json!("left_out"), json!("not_chosen")),
            ("link", _) => (json!("left_out"), json!("does_not_rebuild")),
            _ => (json!("saved"), Value::Null),
        };
        assert_eq!((&other["state"], &other["reason"]), (&ends.0, &ends.1), "{how} {asked}: {other}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A loop of links, made by a copy since Save and Insert Design refuse to make one, ends at any level: a file linking itself, a sibling
/// linking it back, three files, each linked by the master or a level further down (whose file, passing values into the loop, its own
/// drive leaves out); the master in the loop by its file; a loop whose closing link passes nothing; a file linking itself saved without
/// its linked bodies. Each file in the loop is left out with it.
#[test]
fn a_loop_of_links_ends_at_any_level() {
    let dir = folder("loops");
    let p = |n: &str| dir.join(n);
    // The master links `top`, or `x.sc`, which links it a level further down, while it is a plain part; `closing` is then copied over
    // `over`, and the records follow the copy.
    let case = |top: &str, closing: &str, over: &str, deeper: bool| {
        let first = match deeper {
            true => {
                linking(&p("x.sc"), "6 mm", &p(top), true);
                p("x.sc")
            }
            false => p(top),
        };
        let mut s = master(&dir, &[(&first, "Top")], "11 mm");
        std::fs::copy(p(closing), p(over)).unwrap();
        if deeper {
            let mut x = opened(&first);
            record_now(&mut x, &p(top));
            run(&mut x, "file.save", json!({}));
        }
        record_now(&mut s, &first);
        ends(&s)
    };
    let looped = |reply: &Value, file: &str, chain: &[&str]| {
        let r = row(reply, file);
        let chain = chain.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(" → ");
        assert_eq!(r["reason"], "kept_bodies", "{file}: {reply}");
        assert!(r["detail"].as_str().is_some_and(|d| d.contains("links back to one that links it") && d.contains(&chain)), "{chain}: {r}");
    };
    save_part(&p("a.sc"), "h", "5 mm", &[]);
    linking(&p("a-closing.sc"), "6 mm", &p("a.sc"), true);
    save_part(&p("d.sc"), "h", "5 mm", &[]);
    linking(&p("c.sc"), "6 mm", &p("d.sc"), true);
    linking(&p("d-closing.sc"), "7 mm", &p("c.sc"), true);
    save_part(&p("g.sc"), "h", "5 mm", &[]);
    linking(&p("f.sc"), "6 mm", &p("g.sc"), true);
    linking(&p("e.sc"), "7 mm", &p("f.sc"), true);
    linking(&p("g-closing.sc"), "8 mm", &p("e.sc"), true);
    let loops: [(&str, &str, &str, &[&str]); 3] = [
        ("a.sc", "a-closing.sc", "a.sc", &["a.sc", "a.sc"]),
        ("c.sc", "d-closing.sc", "d.sc", &["c.sc", "d.sc", "c.sc"]),
        ("e.sc", "g-closing.sc", "g.sc", &["e.sc", "f.sc", "g.sc", "e.sc"]),
    ];
    for deeper in [false, true] {
        for (top, closing, over, chain) in loops {
            let reply = case(top, closing, over, deeper);
            looped(&reply, top, chain);
            if deeper {
                // The file above passes values into the loop, which its own drive meets.
                let x = row(&reply, "x.sc");
                assert_eq!(x["reason"], "does_not_rebuild", "{x}");
            }
            // Put the file copied over back.
            drop(save_part(&p(over), "h", "5 mm", &[]));
        }
    }
    // Through the master: it is in the loop as its file.
    save_part(&p("m.sc"), "h", "5 mm", &[]);
    linking(&p("b.sc"), "6 mm", &p("m.sc"), true);
    let mut m = Session::default();
    run(&mut m, "parameters.add", json!({"name": "value", "expression": "11 mm"}));
    run(&mut m, "component.insert_design", json!({"path": p("b.sc"), "name": "B", "parameter_expressions": {"h": "value"}}));
    run(&mut m, "file.save", json!({"path": p("m-closing.sc")}));
    std::fs::copy(p("m-closing.sc"), p("m.sc")).unwrap();
    looped(&ends(&opened(&p("m.sc"))), "b.sc", &["m.sc", "b.sc", "m.sc"]);
    // A loop whose closing link passes nothing, and a file linking itself saved without its linked bodies.
    save_part(&p("y.sc"), "h", "5 mm", &[]);
    let mut y = Session::default();
    run(&mut y, "parameters.add", json!({"name": "h", "expression": "6 mm"}));
    run(&mut y, "component.insert_design", json!({"path": p("y.sc"), "name": "Itself"}));
    run(&mut y, "file.save", json!({"path": p("y-closing.sc")}));
    looped(&case("y.sc", "y-closing.sc", "y.sc", false), "y.sc", &["y.sc", "y.sc"]);
    save_part(&p("l.sc"), "h", "5 mm", &[]);
    linking(&p("l-closing.sc"), "6 mm", &p("l.sc"), false);
    looped(&case("l.sc", "l-closing.sc", "l.sc", false), "l.sc", &["l.sc", "l.sc"]);
    let _ = std::fs::remove_dir_all(dir);
}

/// A link refuses a value outside a limit a part declares. A value written to the mid file that its link inside would pass past
/// the leaf's limit (a limit the leaf gained after everything was built) leaves the mid file out naming the rule, and the mid file keeps
/// its bytes: a refused edit loses nothing. In another mid file a rule drives `inner`, which its link inside passes on, past that
/// limit once `h` passes 6.5 mm. Its own edit runs no drive, so writing `h = 7 mm` builds; a link's build drives `inner`: left out,
/// naming the rule.
#[test]
fn a_value_its_link_inside_would_pass_past_a_limit_leaves_the_file_out() {
    let dir = folder("inside-limit");
    let (leaf, mid) = (dir.join("leaf.sc"), dir.join("mid.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    linking(&mid, "6 mm", &leaf, true);
    let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
    let mut part = opened(&leaf);
    let rule = json!({"id": "limit", "name": "Leaf limit", "condition": {"type": "always"},
        "effect": {"type": "parameter_range", "parameter": "h", "minimum": "1 mm", "maximum": "8 mm"}});
    run(&mut part, "config.configure", json!({"params": ["h"]}));
    run(&mut part, "config.rule", json!({"rule": rule}));
    run(&mut part, "file.save", json!({}));
    let mut middle = opened(&mid);
    record_now(&mut middle, &leaf);
    run(&mut middle, "file.save", json!({}));
    record_now(&mut s, &mid);
    let before = std::fs::read(&mid).unwrap();
    let done = write(&mut s, json!({}));
    let left = row(&done, "mid.sc");
    assert!(left["reason"] == "does_not_rebuild" && left["detail"].as_str().is_some_and(|d| d.contains("Leaf limit")), "{done}");
    assert_eq!(std::fs::read(&mid).unwrap(), before, "nothing written");
    let driven = dir.join("driven.sc");
    let mut d = Session::default();
    for name in ["h", "inner"] {
        run(&mut d, "parameters.add", json!({"name": name, "expression": "6 mm"}));
    }
    run(&mut d, "component.insert_design", json!({"path": leaf, "name": "Inner", "parameter_expressions": {"h": "inner"}}));
    run(&mut d, "file.save", json!({"path": driven, "linked_bodies": true}));
    let mut s = master(&dir, &[(&driven, "Driven")], "7 mm");
    let past = json!({"type": "parameter", "parameter": "h", "operator": "gt", "expression": "6.5 mm"});
    let drive = json!({"id": "up", "name": "Mid drive", "condition": past, "effect": {"type": "drive_parameter", "parameter": "inner", "expression": "h + 2 mm"}});
    run(&mut d, "config.configure", json!({"params": ["inner"]}));
    run(&mut d, "config.rule", json!({"rule": drive}));
    run(&mut d, "file.save", json!({}));
    record_now(&mut s, &driven);
    std::fs::copy(&driven, backup(&driven)).unwrap();
    let before = disk(std::slice::from_ref(&driven));
    let done = write(&mut s, json!({}));
    assert!(row(&done, "driven.sc")["detail"].as_str().is_some_and(|d| d.ends_with("rule `Mid drive` changes it")), "{done}");
    assert_eq!(disk(std::slice::from_ref(&driven)), before, "nothing written, the backup kept");
    let _ = std::fs::remove_dir_all(dir);
}

/// What is saved rebuilds: the file below a link inside that passes a written value down is there (ready), gone, changed since the file
/// read it, or does not rebuild at the value; each of the last three leaves the file out with that link's name and its own reason.
#[test]
fn a_link_inside_that_cannot_follow_leaves_its_file_out_with_its_reason() {
    let dir = folder("inside");
    let (leaf, mid) = (dir.join("leaf.sc"), dir.join("mid.sc"));
    for (case, said) in
        [("there", None), ("gone", Some("Inner keeps its bodies:")), ("changed", Some("Inner keeps its bodies: ")), ("refused", Some("Inner"))]
    {
        save_part(&leaf, "h", "5 mm", &[]);
        linking(&mid, "6 mm", &leaf, true);
        let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
        match case {
            "gone" => std::fs::remove_file(&leaf).unwrap(),
            "changed" => drop(save_part(&leaf, "h", "5.5 mm", &[])),
            "refused" => {
                // A leaf whose `h` is an angle now: a length passed to it is refused. The mid file has it as it is now.
                let mut part = Session::default();
                run(&mut part, "parameters.add", json!({"name": "h", "expression": "30 deg"}));
                run(&mut part, "solid.box", json!({"length": 10, "width": 20, "height": 5, "body_name": "Box"}));
                run(&mut part, "file.save", json!({"path": leaf}));
                let mut middle = opened(&mid);
                record_now(&mut middle, &leaf);
                run(&mut middle, "file.save", json!({}));
                record_now(&mut s, &mid);
            }
            _ => {}
        }
        let shown = preview(&mut s, json!({}));
        let r = row(&shown, "mid.sc");
        match said {
            None => assert_eq!(r["state"], "ready", "{case}: {r}"),
            Some(said) => {
                assert_eq!(r["reason"], "does_not_rebuild", "{case}: {r}");
                assert!(r["detail"].as_str().is_some_and(|d| d.contains(said)), "{case}: {r}");
            }
        }
        let _ = std::fs::remove_file(&leaf);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Two prepares give the same token with nothing changed: cold, after another design drove the files below at other values (they stay
/// open), with a link inside to a configuration, and with a file below saved without its linked bodies, warmed by a caller with wider
/// access; on the window thread and on another.
#[test]
fn preparing_twice_gives_the_same_token_cold_and_warm() {
    let dir = folder("twice");
    let (leaf, mid, lean, other) = (dir.join("leaf.sc"), dir.join("mid.sc"), dir.join("lean.sc"), dir.join("other.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    save_part(&other, "h", "5 mm", &[]);
    // The mid file links the leaf in a configuration of its own, and a lean file that links the other part without its bodies.
    let mut configured = Session::default();
    run(&mut configured, "parameters.add", json!({"name": "h", "expression": "5 mm"}));
    run(&mut configured, "solid.box", json!({"length": 10, "width": 20, "height": "h", "body_name": "Box"}));
    run(&mut configured, "config.configure", json!({"params": ["h"]}));
    run(&mut configured, "config.row", json!({"name": "Tall", "values": {"h": "30 mm"}}));
    run(&mut configured, "file.save", json!({"path": leaf}));
    let mut thin = Session::default();
    run(&mut thin, "parameters.add", json!({"name": "h", "expression": "6 mm"}));
    run(&mut thin, "component.insert_design", json!({"path": other, "name": "Plain"}));
    run(&mut thin, "file.save", json!({"path": lean, "linked_bodies": false}));
    let mut m = Session::default();
    run(&mut m, "parameters.add", json!({"name": "h", "expression": "6 mm"}));
    run(&mut m, "component.insert_design", json!({"path": leaf, "name": "Inner", "configuration": "Tall", "parameter_expressions": {"h": "h"}}));
    run(&mut m, "component.insert_design", json!({"path": lean, "name": "Lean", "parameter_expressions": {"h": "h"}}));
    run(&mut m, "file.save", json!({"path": mid}));
    let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
    let token = |s: &mut Session| preview(s, json!({}))["preview"].clone();
    let cold = token(&mut s);
    assert_eq!(row(&preview(&mut s, json!({})), "mid.sc")["state"], "ready");
    assert_eq!(token(&mut s), cold, "a second time");
    // Another design drives the mid file, and the files below it, at other values; the master's own drive is another session's.
    let mut driver = opened(&dir.join("master.sc"));
    for value in ["12 mm", "13 mm"] {
        run(&mut driver, "parameters.change", json!({"changes": {"value": value}}));
    }
    assert_eq!(token(&mut s), cold, "after other drives");
    // Warmed by a caller that may read every folder, then asked by one that may read this one only.
    let wide = token(&mut s);
    let scope = Some(solidcraft_io::vfs::PathScope::new([dir.clone()]));
    assert_eq!(solidcraft_io::vfs::scoped(scope, || token(&mut s)), wide, "a caller with this folder only");
    assert_eq!(Value::String(planned(&s, &json!({})).token), cold, "on another thread");
    let _ = std::fs::remove_dir_all(dir);
}

/// A file with links of its own saved without its linked bodies reads them back before it is prepared, those its values do not drive too:
/// it is written, with the files below untouched. Read back on worker threads (two links), each job reads under the caller's folders: a
/// file a job reads outside them leaves the file out, and a caller that may read it gets it written.
#[test]
fn bodies_left_out_of_a_file_are_read_back_under_the_callers_folders() {
    let dir = folder("lean");
    let away = folder("lean-away");
    let (one, two, far, lean) = (dir.join("one.sc"), dir.join("two.sc"), away.join("far.sc"), dir.join("lean.sc"));
    for path in [&one, &two, &far] {
        save_part(path, "h", "5 mm", &[]);
    }
    let thin = |links: &[(&Path, &str)]| {
        let mut part = Session::default();
        run(&mut part, "parameters.add", json!({"name": "lift", "expression": "6 mm"}));
        for (path, name) in links {
            run(&mut part, "component.insert_design", json!({"path": path, "name": name}));
        }
        run(&mut part, "file.save", json!({"path": lean, "linked_bodies": false}));
    };
    // Neither link is driven: both are read back.
    thin(&[(&one, "One"), (&two, "Two")]);
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "value", "expression": "12 mm"}));
    run(&mut s, "component.insert_design", json!({"path": lean, "name": "Lean", "parameter_expressions": {"lift": "value"}}));
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    let below = disk(&[one.clone(), two.clone()]);
    let done = write(&mut s, json!({}));
    assert_eq!((states(&done), disk(&[one.clone(), two.clone()])), (vec!["saved"], below), "{done}");
    // Both links are the caller's to read, so both are read back on the workers; the second is itself saved without its bodies and links
    // a file outside the caller's folders, which its job reads.
    let mut two_thin = Session::default();
    run(&mut two_thin, "component.insert_design", json!({"path": far, "name": "Far"}));
    run(&mut two_thin, "file.save", json!({"path": two, "linked_bodies": false}));
    thin(&[(&one, "One"), (&two, "Two")]);
    let mut s = Session::default();
    run(&mut s, "parameters.add", json!({"name": "value", "expression": "12 mm"}));
    run(&mut s, "component.insert_design", json!({"path": lean, "name": "Lean", "parameter_expressions": {"lift": "value"}}));
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    let mut only = |roots: Vec<PathBuf>| {
        let scope = Some(solidcraft_io::vfs::PathScope::new(roots));
        solidcraft_io::vfs::scoped(scope, || preview(&mut s, json!({})))
    };
    let narrow = only(vec![dir.clone()]);
    assert_eq!(row(&narrow, "lean.sc")["reason"], "does_not_rebuild", "{narrow}");
    assert_eq!(states(&only(vec![dir.clone(), away.clone()])), ["ready"]);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(away);
}

/// A file below outside the caller's folders is left out as unreadable, not read, and leaves the file that passes it a value out with
/// the refusal.
/// An importer's link that carries values (only a file edited by hand has one) leaves it out too, and no importer runs.
#[test]
fn a_file_below_the_caller_may_not_read_leaves_the_file_out() {
    let dir = folder("refused-below");
    let away = folder("refused-away");
    let (leaf, mid) = (away.join("leaf.sc"), dir.join("mid.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    linking(&mid, "6 mm", &leaf, true);
    let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
    let scope = Some(solidcraft_io::vfs::PathScope::new([dir.clone()]));
    let refused = solidcraft_io::vfs::scoped(scope, || preview(&mut s, json!({})));
    assert_eq!(row(&refused, "mid.sc")["reason"], "does_not_rebuild", "{refused}");
    assert_eq!(row(&refused, "leaf.sc")["reason"], "unreadable", "the file below is not read: {refused}");
    // Not read: another file there gives the same preview.
    let kept = std::fs::read(&leaf).unwrap();
    save_part(&leaf, "h", "5.5 mm", &[]);
    let scope = Some(solidcraft_io::vfs::PathScope::new([dir.clone()]));
    let again = solidcraft_io::vfs::scoped(scope, || preview(&mut s, json!({})));
    assert_eq!(again["preview"], refused["preview"], "{again}");
    std::fs::write(&leaf, kept).unwrap();
    assert_eq!(states(&preview(&mut s, json!({}))), ["ready", "ready"], "a caller that may read it: the file below is written too");
    // An importer's link with values.
    let mut part = opened(&mid);
    let importer = solidcraft_doc::LinkImporter { format: "example.importer".into(), plugin: Some("example".into()), ..Default::default() };
    part.doc_mut().links.values_mut().for_each(|l| l.importer = Some(importer.clone()));
    run(&mut part, "file.save", json!({}));
    record_now(&mut s, &mid);
    let r = row(&preview(&mut s, json!({})), "mid.sc").clone();
    assert_eq!(r["state"], "left_out", "{r}");
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(away);
}

/// A font a text below names by its path is read under the caller's folders, on the evaluation's worker threads too (two components):
/// outside them the font file may not be read, and it adds nothing to the preview: its token is the one made with the font file moved
/// away (since #23843 such a text builds from the outlines saved in its design). A caller that may read the font's folder gets the same
/// token as one with no limit.
#[test]
fn a_font_below_is_read_under_the_callers_folders() {
    let dir = folder("font-below");
    let fonts = folder("font-away");
    let font = fonts.join("Bold.ttf");
    std::fs::copy(concat!(env!("OUT_DIR"), "/package-inputs/assets/fonts/biz-udp-gothic/BIZUDPGothic-Regular.ttf"), &font).unwrap();
    let (leaf, mid) = (dir.join("leaf.sc"), dir.join("mid.sc"));
    let mut part = Session::default();
    run(&mut part, "parameters.add", json!({"name": "h", "expression": "5 mm"}));
    run(&mut part, "solid.box", json!({"length": 10, "width": 20, "height": "h", "body_name": "Box"}));
    for name in ["One", "Two"] {
        run(&mut part, "component.create", json!({"name": name}));
        run(&mut part, "component.activate", json!({"component": name}));
        run(&mut part, "sketch.create", json!({"plane": "XY", "name": format!("{name} text")}));
        run(&mut part, "sketch.text", json!({"text": "I", "at": [0, 0], "height": 10, "font": font}));
        run(&mut part, "sketch.finish", json!({}));
        run(&mut part, "solid.extrude", json!({"sketch": format!("{name} text"), "distance": 2, "body_name": name}));
        run(&mut part, "component.activate", json!({"component": "root"}));
    }
    run(&mut part, "file.save", json!({"path": leaf, "cache": false}));
    linking(&mid, "6 mm", &leaf, true);
    let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
    let under = |roots: Vec<PathBuf>, s: &mut Session| {
        let scope = Some(solidcraft_io::vfs::PathScope::new(roots));
        solidcraft_io::vfs::scoped(scope, || preview(s, json!({})))["preview"].clone()
    };
    let scope = Some(solidcraft_io::vfs::PathScope::new([dir.clone()]));
    let font_path = font.to_string_lossy().into_owned();
    assert!(solidcraft_io::vfs::scoped(scope, || solidcraft_io::vfs::check(&font_path)).is_err(), "the font is outside the caller's folders");
    let narrow = under(vec![dir.clone()], &mut s);
    // The font file moved away for one preview, and put back when the guard drops, also if an assertion fails.
    struct Back(PathBuf, PathBuf);
    impl Drop for Back {
        fn drop(&mut self) {
            let _ = std::fs::rename(&self.1, &self.0);
        }
    }
    let gone = {
        let _back = Back(font.clone(), fonts.join("Bold.ttf.away"));
        std::fs::rename(&font, fonts.join("Bold.ttf.away")).unwrap();
        preview(&mut s, json!({}))["preview"].clone()
    };
    assert!(font.exists(), "the font is back");
    assert_eq!(narrow, gone, "the font outside the caller's folders adds nothing");
    let wide = under(vec![dir.clone(), fonts.clone()], &mut s);
    let free = preview(&mut s, json!({}))["preview"].clone();
    assert_eq!(wide, free, "a caller that may read the font");
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(fonts);
}

/// One placement of `x.sc` in the generated conflicts: who holds it (this design, or an owner file of its own), its reason of its own
/// (none, or one of three), and what it asks of `h`, which the file holds as 5 mm.
#[derive(Clone, Copy, Debug)]
struct Placed {
    in_owner: bool,
    stop: Option<WriteReason>,
    ask: &'static str,
}

/// The facts of `x.sc` with `placed` and the choice of the placement `choice`, and of each owner file, which this design links with no
/// value and which holds that one placement.
fn conflict_facts(placed: &[Placed], choice: Option<usize>, written: Option<&str>) -> Vec<FileFacts> {
    let owner = |k: usize| format!("o{k}.sc");
    let placement = |(k, p): (usize, &Placed)| {
        let mut f = PlacementFacts {
            component: 100 + k as u64,
            name: format!("P{k}"),
            owner: p.in_owner.then(|| owner(k)),
            as_read: Some(true),
            records: true,
            asked: [("h".to_string(), p.ask.to_string())].into(),
            ..PlacementFacts::default()
        };
        match p.stop {
            Some(WriteReason::KeptBodies) => f.kept = Some("its file is gone".into()),
            Some(WriteReason::NotAsRead) => f.as_read = Some(false),
            Some(_) => f.configuration = true,
            None => {}
        }
        f
    };
    let x = FileFacts {
        path: "x.sc".into(),
        placements: placed.iter().enumerate().map(placement).collect(),
        chosen: true,
        own: [("h".to_string(), "5 mm".to_string())].into(),
        writable: ["h".to_string()].into(),
        prepared: written.map(|h| Prepared { fails: None, evaluated: [("h".to_string(), h.to_string())].into() }),
        choice: choice.map(|k| (placed[k].in_owner.then(|| owner(k)), 100 + k as u64)),
        ..FileFacts::default()
    };
    let owners = placed.iter().enumerate().filter(|(_, p)| p.in_owner).map(|(k, _)| FileFacts {
        path: owner(k),
        placements: vec![PlacementFacts {
            component: k as u64,
            name: format!("O{k}"),
            as_read: Some(true),
            records: true,
            ..PlacementFacts::default()
        }],
        chosen: true,
        ..FileFacts::default()
    });
    owners.chain([x]).collect()
}

/// Every arrangement of two and three placements of one file, each held by this design or by an owner file, each with no reason of its own
/// or one of three, each asking one of two values; with no choice and with the choice of each placement. What is expected is worked out
/// here from the rules: only a placement with no reason of its own is on a side; a file one of whose placements has a reason is left
/// out for it and offers no choice; with two values asked and no choice the file is left out as a conflict, with the sides by value in
/// the order of their first placement; a choice of a placement on a side writes its value, and the others are still asked for theirs; a
/// choice is refused when the values agree or it names a placement on no side. An owner is written exactly when the file is (it records
/// it), whichever side its placement is on.
#[test]
fn a_choice_between_placements_decides_as_the_rules_say() {
    let stops = [None, Some(WriteReason::KeptBodies), Some(WriteReason::NotAsRead), Some(WriteReason::Configuration)];
    let one: Vec<Placed> = [false, true]
        .into_iter()
        .flat_map(|in_owner| stops.into_iter().flat_map(move |stop| ["8 mm", "9 mm"].map(|ask| Placed { in_owner, stop, ask })))
        .collect();
    let mut arrangements: Vec<Vec<Placed>> = one.iter().flat_map(|a| one.iter().map(move |b| vec![*a, *b])).collect();
    arrangements
        .extend(arrangements.clone().into_iter().flat_map(|two| one.iter().map(move |c| [two.clone(), vec![*c]].concat())).collect::<Vec<_>>());
    let (mut cases, mut seen) = (0, BTreeSet::new());
    for placed in &arrangements {
        let counted: Vec<usize> = (0..placed.len()).filter(|&k| placed[k].stop.is_none()).collect();
        let mut values: Vec<&str> = Vec::new();
        for &k in &counted {
            if !values.contains(&placed[k].ask) {
                values.push(placed[k].ask);
            }
        }
        let stopped = placed.iter().filter_map(|p| p.stop).min();
        let conflict = values.len() > 1;
        for choice in [None].into_iter().chain((0..placed.len()).map(Some)) {
            cases += 1;
            let refused = choice.is_some_and(|k| !conflict || placed[k].stop.is_some());
            // What is written, when the file is: the chosen value, or the one all agree on.
            let value = match (stopped, conflict, choice) {
                (Some(_), ..) | (None, true, None) => None,
                (None, true, Some(k)) => Some(placed[k].ask),
                (None, false, _) => values.first().copied(),
            };
            let facts = conflict_facts(placed, choice, value.filter(|_| !refused));
            let x = facts.last().unwrap();
            assert_eq!(super::choice_refused(x).is_some(), refused, "{placed:?} {choice:?}");
            if refused {
                continue;
            }
            let rows = decide(&facts);
            let row = rows.iter().find(|r| r.path == "x.sc").unwrap();
            let (state, reason) = match (stopped, value) {
                (Some(r), _) => (WriteState::LeftOut, Some(r)),
                (None, None) => (WriteState::LeftOut, Some(WriteReason::Conflict)),
                (None, Some(_)) => (WriteState::Ready, None),
            };
            seen.insert(format!("{state:?} {reason:?} {}", choice.is_some()));
            assert_eq!((row.state, row.reason), (state, reason), "{placed:?} {choice:?}: {row:?}");
            let changes: Vec<_> = row.changes.iter().map(|c| (c.name.as_str(), c.old.as_deref(), c.new.as_str())).collect();
            assert_eq!(changes, value.map(|v| ("h", Some("5 mm"), v)).into_iter().collect::<Vec<_>>(), "{placed:?} {choice:?}");
            // The sides: shown only when nothing before the conflict stops the file.
            let sides: Vec<(String, Vec<usize>)> = match stopped.is_none() && conflict {
                true => values.iter().map(|v| (v.to_string(), counted.iter().copied().filter(|&k| placed[k].ask == *v).collect())).collect(),
                false => Vec::new(),
            };
            let got: Vec<(String, Vec<usize>)> = row.sides.iter().map(|s| (s.values["h"].clone(), s.placements.clone())).collect();
            assert_eq!(got, sides, "{placed:?} {choice:?}");
            let chosen = choice.filter(|_| !sides.is_empty()).map(|k| values.iter().position(|v| *v == placed[k].ask).unwrap());
            assert_eq!(row.chosen, chosen, "{placed:?} {choice:?}");
            let still: Vec<(u64, Option<String>, String)> = match (chosen, value) {
                (Some(_), Some(v)) => {
                    let other = placed.iter().enumerate().filter(|(_, p)| p.ask != v);
                    other.map(|(k, p)| (100 + k as u64, p.in_owner.then(|| format!("o{k}.sc")), p.ask.to_string())).collect()
                }
                _ => Vec::new(),
            };
            let got: Vec<_> = row.still_differ.iter().map(|p| (p.component, p.held_in.clone(), p.values["h"].clone())).collect();
            assert_eq!(got, still, "{placed:?} {choice:?}");
            for (k, _) in placed.iter().enumerate().filter(|(_, p)| p.in_owner) {
                let owner = rows.iter().find(|r| r.path == format!("o{k}.sc")).unwrap();
                let records: Vec<&str> = owner.records.iter().map(String::as_str).collect();
                let want = if state == WriteState::Ready { (WriteState::Ready, vec!["x.sc"]) } else { (WriteState::Unchanged, vec![]) };
                assert_eq!((owner.state, records), want, "{placed:?} {choice:?}: owner {k}");
            }
        }
    }
    assert!(cases > 4000, "{cases}");
    assert!(seen.len() >= 6, "every outcome is met: {seen:?}");
}

/// What a side is, beyond one parameter. Values within the comparison's reach of the first one asked are one side, so three such asks
/// are no conflict. A placement that asks only part of the chosen side's values is not left differing. A parameter the chosen side asks
/// nothing of keeps the file's own value, and the placements that ask it otherwise are still asked for theirs. A placement that asks
/// none of the values in question is on no side, and what it asks of the others is written.
#[test]
fn a_side_is_what_its_placements_ask_of_the_values_in_question() {
    let file = |asked: &[&[(&str, &str)]], choice: Option<u64>, own: &[(&str, &str)]| {
        let placement = |(k, asks): (usize, &&[(&str, &str)])| PlacementFacts {
            component: k as u64,
            name: format!("P{k}"),
            as_read: Some(true),
            records: true,
            asked: asks.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(),
            ..PlacementFacts::default()
        };
        let own: BTreeMap<String, String> = own.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
        FileFacts {
            path: "x.sc".into(),
            placements: asked.iter().enumerate().map(placement).collect(),
            chosen: true,
            writable: own.keys().cloned().collect(),
            own,
            choice: choice.map(|c| (None, c)),
            ..FileFacts::default()
        }
    };
    let changes = |f: &FileFacts| super::changes(f).into_iter().map(|c| (c.name, c.new)).collect::<Vec<_>>();
    let pairs = |v: &[(&str, &str)]| v.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect::<Vec<_>>();
    // Three asks, each within 1e-9 of the first, though the last two are not of each other.
    let near = file(&[&[("h", "100 mm")], &[("h", "99.999999925 mm")], &[("h", "100.000000075 mm")]], None, &[("h", "5 mm")]);
    assert!(super::sides(&near).conflict.is_empty() && super::choice_refused(&FileFacts { choice: Some((None, 0)), ..near.clone() }).is_some());
    assert_eq!(changes(&near), pairs(&[("h", "100 mm")]));
    // Part of the chosen side's values: not left differing.
    let part = file(&[&[("x", "1 mm"), ("y", "1 mm")], &[("x", "2 mm"), ("y", "2 mm")], &[("x", "1 mm")]], Some(0), &[("x", "0 mm"), ("y", "0 mm")]);
    let s = super::sides(&part);
    assert_eq!((s.conflict.as_slice(), s.sides.len(), s.chosen), (["x".to_string(), "y".to_string()].as_slice(), 3, Some(0)));
    assert_eq!(super::aside(&part, &s), [false, true, false]);
    assert_eq!(changes(&part), pairs(&[("x", "1 mm"), ("y", "1 mm")]));
    // `y`, which the chosen side asks nothing of, stays as the file holds it; both others are still asked for theirs.
    let omitted = file(&[&[("x", "1 mm")], &[("x", "2 mm"), ("y", "2 mm")], &[("y", "3 mm")]], Some(0), &[("x", "0 mm"), ("y", "0 mm")]);
    assert_eq!(super::aside(&omitted, &super::sides(&omitted)), [false, true, true]);
    assert_eq!(changes(&omitted), pairs(&[("x", "1 mm")]));
    // `z` is in question nowhere: its placement is on no side, and its value is written beside the chosen one.
    let beside = file(&[&[("x", "1 mm")], &[("x", "2 mm")], &[("z", "7 mm")]], Some(0), &[("x", "0 mm"), ("z", "0 mm")]);
    let s = super::sides(&beside);
    assert_eq!(
        (s.sides.iter().map(|side| side.1.clone()).collect::<Vec<_>>(), super::aside(&beside, &s)),
        (vec![vec![0], vec![1]], vec![false, true, false])
    );
    assert_eq!(changes(&beside), pairs(&[("x", "1 mm"), ("z", "7 mm")]));
    let row = &decide(&[FileFacts {
        prepared: Some(Prepared { fails: None, evaluated: pairs(&[("x", "1 mm"), ("z", "7 mm")]).into_iter().collect() }),
        ..beside
    }])[0];
    assert_eq!((row.state, row.chosen, row.still_differ.iter().map(|p| p.component).collect::<Vec<_>>()), (WriteState::Ready, Some(0), vec![1]));
}

/// The rows of `reply` for `file`: its state and reason, and its sides as `[value of h, [placement names]]`.
fn sides_of(reply: &Value, file: &str) -> (Value, Value, Vec<(String, Vec<String>)>) {
    let r = row(reply, file);
    let name = |i: &Value| r["placements"][i.as_u64().unwrap() as usize]["name"].as_str().unwrap().to_owned();
    let sides = r["sides"].as_array().map(|sides| {
        sides
            .iter()
            .map(|s| (s["values"]["h"].as_str().unwrap().to_owned(), s["placements"].as_array().unwrap().iter().map(name).collect()))
            .collect()
    });
    (r["state"].clone(), r["reason"].clone(), sides.unwrap_or_default())
}

/// The choice of `file`'s placement `name` in `reply`, as the window sends it.
fn choice_of(reply: &Value, file: &str, name: &str) -> Value {
    let r = row(reply, file);
    let p = r["placements"].as_array().unwrap().iter().find(|p| p["name"] == name).unwrap();
    json!({"file": r["path"], "in": p.get("in"), "component": p["component"]})
}

/// The choice of `file`'s placement held in `held` (`None`: this design) in `reply`, as the window sends it.
fn choice_in(reply: &Value, file: &str, held: Option<&Path>) -> Value {
    let r = row(reply, file);
    let held = held.map(|h| Value::String(h.display().to_string()));
    let p = r["placements"].as_array().unwrap().iter().find(|p| p.get("in").cloned() == held).unwrap();
    json!({"file": r["path"], "in": p.get("in"), "component": p["component"]})
}

/// Two designs ask `tray.sc` for different heights: this one (`Tray`, 7 mm) and `frame.sc` (its `Tray`, its own 9 mm). With no choice the
/// tray is left out with both sides, nothing is written and no backup is made. A choice writes that side's value; the placement on the
/// other side takes in the tray as saved, built at its own value, and keeps its "values differ" mark, through Update Links too. Each
/// side in turn.
#[test]
fn two_owners_ask_different_values_and_a_choice_writes_one_side() {
    for pick_frame in [false, true] {
        let dir = folder(&format!("choice-{pick_frame}"));
        let (tray, frame) = (dir.join("tray.sc"), dir.join("frame.sc"));
        save_part(&tray, "h", "5 mm", &[]);
        owning(&frame, "9 mm", &[(&tray, "Tray", Some("h"))], true);
        let mut s = master(&dir, &[(&tray, "Tray")], "7 mm");
        run(&mut s, "component.insert_design", json!({"path": frame, "name": "Frame"}));
        run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
        let before = disk(&[tray.clone(), frame.clone()]);
        let shown = preview(&mut s, json!({}));
        let sides = vec![("7 mm".to_string(), vec!["Tray".to_string()]), ("9 mm".to_string(), vec!["Tray".to_string()])];
        assert_eq!(sides_of(&shown, "tray.sc"), (json!("left_out"), json!("conflict"), sides), "{shown}");
        let done = write_shown(&mut s, json!({}), &shown);
        assert_eq!((&done["committed"], disk(&[tray.clone(), frame.clone()])), (&json!(true), before), "{done}");
        assert!(!backup(&tray).exists() && !backup(&frame).exists(), "no file was replaced");
        let asked = json!({"choices": [choice_in(&shown, "tray.sc", pick_frame.then_some(frame.as_path()))]});
        let shown = preview(&mut s, asked.clone());
        let (r, written) = (row(&shown, "tray.sc"), if pick_frame { "9 mm" } else { "7 mm" });
        assert_eq!(
            (&r["state"], &r["chosen"], &r["changes"][0]["new"]),
            (&json!("ready"), &json!(usize::from(pick_frame)), &json!(written)),
            "{shown}"
        );
        assert_eq!(r["still_differ"].as_array().unwrap().len(), 1, "{shown}");
        assert_eq!(row(&shown, "frame.sc")["state"], "ready", "the frame records the tray: {shown}");
        let done = write_shown(&mut s, asked, &shown);
        assert_eq!((states(&done), &done["committed"]), (vec!["saved", "saved"], &json!(true)), "{done}");
        assert_eq!(opened(&tray).doc.own_parameter_values().get("h").map(String::as_str), Some(written));
        // Each placement holds the tray as saved, built at what it passes: no file reads as changed, and only the other side differs.
        let mut f = opened(&frame);
        let mark = |s: &mut Session| {
            let listed = run(s, "component.links", json!({}));
            let entry = listed["links"].as_array().unwrap().iter().find(|l| l["name"] == "Tray").unwrap().clone();
            (entry["changed"].clone(), entry.get("differs").and_then(Value::as_array).map_or(0, Vec::len))
        };
        let marks = ((json!(false), usize::from(pick_frame)), (json!(false), usize::from(!pick_frame)));
        assert_eq!((mark(&mut s), mark(&mut f)), marks.clone(), "the other side keeps its mark");
        assert!(heights(&s).iter().any(|t| (t - 7.0).abs() < 1e-6) && all_at(&heights(&f), 9.0), "{:?} {:?}", heights(&s), heights(&f));
        run(&mut s, "component.update_links", json!({}));
        run(&mut f, "component.update_links", json!({}));
        assert_eq!((mark(&mut s), mark(&mut f)), marks, "after Update Links");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A conflict two levels down shows only once the one above is chosen: `mid.sc` is asked 7 and 9 mm and passes its own `h` to
/// `leaf.sc`, which this design asks 7 mm of too. Until `mid.sc` is chosen the leaf is left out for it; with 9 mm chosen the leaf is asked
/// 7 and 9 mm; with both chosen, the three are written.
#[test]
fn a_conflict_below_shows_once_the_one_above_is_chosen() {
    let dir = folder("choice-below");
    let (mid, leaf) = (dir.join("mid.sc"), dir.join("leaf.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    passing(&mid, "5 mm", &leaf, "h");
    let mut s = master(&dir, &[(&mid, "Low"), (&leaf, "Leaf")], "7 mm");
    run(&mut s, "component.insert_design", json!({"path": mid, "name": "High", "parameter_expressions": {"h": "value + 2 mm"}}));
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    let shown = preview(&mut s, json!({}));
    assert_eq!(sides_of(&shown, "mid.sc").2.len(), 2, "{shown}");
    assert_eq!((sides_of(&shown, "leaf.sc").1, sides_of(&shown, "leaf.sc").2), (json!("owner_not_written"), Vec::new()), "{shown}");
    let high = choice_of(&shown, "mid.sc", "High");
    let shown = preview(&mut s, json!({"choices": [high]}));
    let leaf_sides = vec![("7 mm".to_string(), vec!["Leaf".to_string()]), ("9 mm".to_string(), vec!["Inner".to_string()])];
    assert_eq!(sides_of(&shown, "leaf.sc"), (json!("left_out"), json!("conflict"), leaf_sides), "{shown}");
    let asked = json!({"choices": [high, choice_of(&shown, "leaf.sc", "Leaf")]});
    let done = write(&mut s, asked);
    assert_eq!(states(&done), ["saved", "saved"], "{done}");
    assert_eq!(opened(&leaf).doc.own_parameter_values().get("h").map(String::as_str), Some("7 mm"));
    assert_eq!(opened(&mid).doc.own_parameter_values().get("h").map(String::as_str), Some("9 mm"));
    let _ = std::fs::remove_dir_all(dir);
}

/// A write writes what its preview showed, choices included: one sent with other choices than its preview's writes nothing and answers
/// with the preview of its own; one whose chosen placement is gone since the preview is refused and writes nothing. A choice for a file
/// whose placements agree, for a file not read, or of a placement on no side is refused, as are two choices for one file.
#[test]
fn a_write_writes_the_choices_previewed_and_nothing_else() {
    let dir = folder("choice-write");
    let (tray, door) = (dir.join("tray.sc"), dir.join("door.sc"));
    save_part(&tray, "h", "5 mm", &[]);
    save_part(&door, "h", "5 mm", &[]);
    let mut s = master(&dir, &[(&tray, "Low"), (&door, "Door")], "7 mm");
    run(&mut s, "component.insert_design", json!({"path": tray, "name": "High", "parameter_expressions": {"h": "9 mm"}}));
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    let shown = preview(&mut s, json!({}));
    let [low, high] = ["Low", "High"].map(|name| choice_of(&shown, "tray.sc", name));
    let before = disk(&[tray.clone(), door.clone()]);
    let low_shown = preview(&mut s, json!({"choices": [low]}));
    let other = write_shown(&mut s, json!({"choices": [high]}), &low_shown);
    assert_eq!((&other["committed"], disk(&[tray.clone(), door.clone()])), (&json!(false), before.clone()), "{other}");
    assert_eq!(row(&other, "tray.sc")["chosen"], 1, "the reply is the preview of the choices sent: {other}");
    let refused = |s: &mut Session, p: Value| s.execute("component.write_link_values", &p).map_err(|e| e.to_string());
    for (choices, says) in [
        (json!([choice_of(&shown, "door.sc", "Door")]), "don't ask it for different values"),
        (json!([{"file": dir.join("none.sc"), "component": 1}]), "is no design file read here"),
        (json!([low, high]), "names a file twice"),
        (json!([{"file": tray, "component": 999}]), "links no `tray.sc`"),
        (json!([{"file": tray}]), "must be a list"),
    ] {
        let said = refused(&mut s, json!({"dry_run": true, "choices": choices})).unwrap_err();
        assert!(said.contains(says), "{choices}: {said}");
    }
    // The chosen placement is gone by the write.
    run(&mut s, "component.break_link", json!({"component": "Low"}));
    let said = refused(&mut s, json!({"preview": low_shown["preview"], "choices": [low]})).unwrap_err();
    assert!(said.contains("links no `tray.sc`"), "{said}");
    assert_eq!(disk(&[tray, door]), before, "nothing was written");
    let _ = std::fs::remove_dir_all(dir);
}

/// Every placement still builds the file written by choice. The part declares `w <= h`; `Low` asks `h = 6 mm, w = 5 mm` and is chosen,
/// `High` asks `h` alone. At 4 mm, `High` builds the file as written past the limit: it is named and the file is left out, its bytes as
/// they were. At 5.5 mm, the file is written.
#[test]
fn a_file_written_by_choice_is_built_by_every_placement_on_every_side() {
    for (high, written) in [("4 mm", false), ("5.5 mm", true)] {
        let dir = folder(&format!("choice-limit-{written}"));
        let part = dir.join("part.sc");
        let mut p = save_part(&part, "h", "10 mm", &[("w", "3 mm", "mm")]);
        run(&mut p, "config.configure", json!({"params": ["w"]}));
        let limit = json!({"type": "parameter_range", "parameter": "w", "minimum": "0 mm", "maximum": "h"});
        run(&mut p, "config.rule", json!({"rule": {"id": "rule", "name": "w rule", "condition": {"type": "always"}, "effect": limit}}));
        run(&mut p, "file.save", json!({"path": part}));
        let mut s = Session::default();
        for (name, passed) in [("Low", json!({"h": "6 mm", "w": "5 mm"})), ("High", json!({"h": high}))] {
            run(&mut s, "component.insert_design", json!({"path": part, "name": name, "parameter_expressions": passed}));
        }
        run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
        let shown = preview(&mut s, json!({}));
        assert_eq!(row(&shown, "part.sc")["reason"], "conflict", "{shown}");
        let before = disk(std::slice::from_ref(&part));
        let done = write(&mut s, json!({"choices": [choice_of(&shown, "part.sc", "Low")]}));
        let r = row(&done, "part.sc");
        match written {
            true => assert_eq!(r["state"], "saved", "{done}"),
            false => {
                assert_eq!((&r["reason"], disk(std::slice::from_ref(&part))), (&json!("does_not_rebuild"), before), "{done}");
                assert!(r["detail"].as_str().is_some_and(|d| d.starts_with("High ") && d.contains("w rule")), "{done}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The tabs given to a call, as the window takes them: `busy` ones the window is changing.
fn tabs_of(tabs: &[(&Session, bool)]) -> Vec<TabSnapshot> {
    tabs.iter().map(|(tab, busy)| TabSnapshot::of(tab, *busy).unwrap()).collect()
}

/// A preview of `s` with `tabs` given.
fn tab_preview(s: &mut Session, mut p: Value, tabs: &[(&Session, bool)]) -> Value {
    s.offer_link_values(None, tabs_of(tabs));
    p["dry_run"] = json!(true);
    run(s, "component.write_link_values", p)
}

/// The write of `shown` with `tabs` given as they are now, each edit adopted in its tab as the window adopts it.
fn tab_write(s: &mut Session, p: Value, shown: &Value, tabs: &mut [&mut Session]) -> Value {
    s.offer_link_values(None, tabs.iter().map(|tab| TabSnapshot::of(tab, false).unwrap()).collect());
    let mut reply = write_shown(s, p, shown);
    for edit in s.take_link_value_edits() {
        let tab = tabs.iter_mut().find(|tab| tab.uid == edit.uid()).map(|tab| (&mut **tab, false));
        adopt_link_values(edit, tab, &mut reply);
    }
    reply
}

fn own(s: &Session, name: &str) -> String {
    s.doc.own_parameter_values().get(name).cloned().unwrap_or_default()
}

/// A design open in a tab, with an unsaved edit of its own, gets its values there as one undo step: its file and its backup keep their
/// bytes, and the edit stays, after Undo too. A file on disk the tab records is left out naming it; its sibling below this design is
/// written. A call that gives no tab, as one from elsewhere, leaves the file out as before.
#[test]
fn a_tab_gets_its_values_there_as_one_undo_step_and_its_file_stays() {
    let dir = folder("tab-values");
    let (door, knob, shelf) = (dir.join("door.sc"), dir.join("knob.sc"), dir.join("shelf.sc"));
    save_part(&knob, "h", "5 mm", &[]);
    save_part(&shelf, "h", "5 mm", &[]);
    linking(&door, "5 mm", &knob, true);
    let mut s = master(&dir, &[(&door, "Door"), (&shelf, "Shelf")], "9 mm");
    let mut tab = opened(&door);
    run(&mut tab, "parameters.add", json!({"name": "extra", "expression": "2 mm"}));
    s.open_designs.set([door.display().to_string()]);
    std::fs::copy(&door, backup(&door)).unwrap();
    let before = disk(&[door.clone(), knob.clone()]);
    assert_eq!(row(&preview(&mut s, json!({})), "door.sc")["reason"], "open_in_tab");
    let shown = tab_preview(&mut s, json!({}), &[(&tab, false)]);
    let (d, k) = (row(&shown, "door.sc"), row(&shown, "knob.sc"));
    assert_eq!((&d["state"], &d["tab"], &d["changes"][0]["new"]), (&json!("ready"), &json!(true), &json!("9 mm")), "{shown}");
    let said = "`door.sc`, which links it, is open in a tab: write values from that tab";
    assert_eq!((&k["reason"], k["detail"].as_str()), (&json!("owner_in_tab"), Some(said)), "{shown}");
    let undo = tab.undo.len();
    let done = tab_write(&mut s, json!({}), &shown, &mut [&mut tab]);
    let d = row(&done, "door.sc");
    assert_eq!((&d["state"], d.get("backup"), d.get("records")), (&json!("changed_in_tab"), None, None), "{done}");
    assert_eq!((&done["committed"], &row(&done, "shelf.sc")["state"]), (&json!(true), &json!("saved")), "{done}");
    assert_eq!(disk(&[door.clone(), knob.clone()]), before, "the tab's file, its backup and the file below keep their bytes");
    assert_eq!((own(&tab, "h"), own(&tab, "extra"), tab.undo.len(), tab.is_dirty()), ("9 mm".into(), "2 mm".into(), undo + 1, true));
    run(&mut tab, "edit.undo", json!({}));
    assert_eq!((own(&tab, "h"), own(&tab, "extra")), ("5 mm".into(), "2 mm".into()), "Undo gives back the values and keeps the edit");
    let _ = std::fs::remove_dir_all(dir);
}

/// A tab changed between the preview and the write, and one closed and opened again: nothing is written or adopted, and the reply is the
/// new preview. A tab changed after the write and before its adoption is `failed` alone; the files are saved as planned. An edit no one
/// took is gone with the next call.
#[test]
fn a_tab_is_written_only_as_it_was_previewed() {
    for case in ["edited", "opened again", "changed before adoption"] {
        let dir = folder(&format!("tab-{}", case.replace(' ', "-")));
        let (door, shelf) = (dir.join("door.sc"), dir.join("shelf.sc"));
        save_part(&door, "h", "5 mm", &[]);
        save_part(&shelf, "h", "5 mm", &[]);
        let mut s = master(&dir, &[(&door, "Door"), (&shelf, "Shelf")], "9 mm");
        let mut tab = opened(&door);
        s.open_designs.set([door.display().to_string()]);
        let shown = tab_preview(&mut s, json!({}), &[(&tab, false)]);
        let before = disk(&[door.clone(), shelf.clone()]);
        match case {
            "edited" => {
                run(&mut tab, "parameters.add", json!({"name": "late", "expression": "1 mm"}));
            }
            "opened again" => tab = opened(&door),
            _ => {
                s.offer_link_values(None, tabs_of(&[(&tab, false)]));
                let mut done = write_shown(&mut s, json!({}), &shown);
                run(&mut tab, "parameters.add", json!({"name": "late", "expression": "1 mm"}));
                for edit in s.take_link_value_edits() {
                    adopt_link_values(edit, Some((&mut tab, false)), &mut done);
                }
                assert_eq!((&row(&done, "door.sc")["state"], row(&done, "door.sc")["detail"].as_str()), (&json!("failed"), Some(TAB_CHANGED)));
                assert_eq!((&row(&done, "shelf.sc")["state"], own(&tab, "h"), own(&tab, "late")), (&json!("saved"), "5 mm".into(), "1 mm".into()));
                // An edit the window did not take is not handed to a later call.
                let again = tab_preview(&mut s, json!({}), &[(&tab, false)]);
                s.offer_link_values(None, tabs_of(&[(&tab, false)]));
                assert_eq!(row(&write_shown(&mut s, json!({}), &again), "door.sc")["state"], "changed_in_tab");
                tab_preview(&mut s, json!({}), &[]);
                assert!(s.take_link_value_edits().is_empty(), "{case}");
                let _ = std::fs::remove_dir_all(dir);
                continue;
            }
        }
        let done = tab_write(&mut s, json!({}), &shown, &mut [&mut tab]);
        assert!(done["committed"] == false && done["preview"] != shown["preview"], "{case}: {done}");
        assert_eq!((disk(&[door.clone(), shelf.clone()]), own(&tab, "h")), (before, "5 mm".into()), "{case}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A tab is read from its tab: an unsaved relink there is what the preview follows. Two tabs of one file, each linking another file, are
/// refused, and every file either records is left out naming a tab, also where this design links it itself. A tab that can't be written
/// says why: moves not yet captured, opened read-only, being changed there.
#[test]
fn a_tab_is_read_as_it_is_and_one_that_cant_be_written_says_why() {
    let dir = folder("tab-read");
    let (door, knob, other) = (dir.join("door.sc"), dir.join("knob.sc"), dir.join("other.sc"));
    save_part(&knob, "h", "5 mm", &[]);
    save_part(&other, "h", "5 mm", &[]);
    linking(&door, "5 mm", &knob, true);
    let mut s = master(&dir, &[(&door, "Door"), (&knob, "Knob"), (&other, "Other")], "9 mm");
    s.open_designs.set([door.display().to_string()]);
    let mut relinked = opened(&door);
    run(&mut relinked, "component.relink", json!({"component": "Inner", "path": other}));
    let shown = tab_preview(&mut s, json!({}), &[(&relinked, false)]);
    let placed = |file: &str| row(&shown, file)["placements"].as_array().unwrap().iter().any(|p| p.get("in").is_some());
    assert!(placed("other.sc") && !placed("knob.sc"), "the relinked file is the tab's: {shown}");
    assert_eq!((&row(&shown, "other.sc")["reason"], &row(&shown, "knob.sc")["state"]), (&json!("owner_in_tab"), &json!("ready")), "{shown}");
    let plain = opened(&door);
    let twice = tab_preview(&mut s, json!({}), &[(&relinked, false), (&plain, false)]);
    assert_eq!(row(&twice, "door.sc")["detail"], "open in two tabs: close one", "{twice}");
    assert_eq!([&row(&twice, "knob.sc")["reason"], &row(&twice, "other.sc")["reason"]], [&json!("owner_in_tab"); 2], "{twice}");
    for (case, said) in [
        ("moves", "its tab has moves not yet captured: finish them first"),
        ("read-only", "open read-only in a tab: Save As there first"),
        ("busy", "being changed in its tab, or not in Model: finish there and switch it to Model first"),
        ("a mode", "being changed in its tab, or not in Model: finish there and switch it to Model first"),
        ("a checkpoint", "being changed in its tab, or not in Model: finish there and switch it to Model first"),
    ] {
        let mut tab = opened(&door);
        match case {
            "a mode" => tab.begin_mode(crate::cmd::mode::Mode::Assemble, None),
            "a checkpoint" => {
                tab.checkpoint();
            }
            "moves" => {
                tab.pending_moves.insert(1, solidcraft_doc::IDENTITY);
            }
            "read-only" => tab.read_only = true,
            _ => {}
        }
        let shown = tab_preview(&mut s, json!({}), &[(&tab, case == "busy")]);
        assert_eq!((&row(&shown, "door.sc")["reason"], &row(&shown, "door.sc")["detail"]), (&json!("open_in_tab"), &json!(said)), "{case}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A tab whose design, prepared, a placement builds otherwise than it would be written (the part's limit, crossed by an unsaved edit in
/// the tab), and one that does not rebuild at its values (an unsaved box as high as `9 mm - h`): left out, naming the rule or the feature.
#[test]
fn a_tab_that_would_not_build_at_its_values_is_left_out() {
    let dir = folder("tab-build");
    let (limited, plain) = (dir.join("limited.sc"), dir.join("plain.sc"));
    let mut p = save_part(&limited, "h", "10 mm", &[("w", "3 mm", "mm")]);
    let limit = json!({"type": "parameter_range", "parameter": "w", "minimum": "0 mm", "maximum": "h"});
    run(&mut p, "config.configure", json!({"params": ["w"]}));
    run(&mut p, "config.rule", json!({"rule": {"id": "limit", "name": "Width limit", "condition": {"type": "always"}, "effect": limit}}));
    run(&mut p, "file.save", json!({"path": limited}));
    save_part(&plain, "h", "5 mm", &[]);
    for (part, passed, said) in [(&limited, json!({"w": "8 mm"}), "Width limit"), (&plain, json!({"h": "9 mm"}), "feature Box2 fails")] {
        let mut s = Session::default();
        run(&mut s, "component.insert_design", json!({"path": part, "name": "Part", "parameter_expressions": passed}));
        run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
        s.open_designs.set([part.display().to_string()]);
        let mut tab = opened(part);
        match said {
            "Width limit" => drop(run(&mut tab, "parameters.change", json!({"changes": {"h": "6 mm"}}))),
            _ => {
                run(&mut tab, "parameters.add", json!({"name": "d", "expression": "9 mm - h"}));
                run(&mut tab, "solid.box", json!({"length": 5, "width": 5, "height": "d", "body_name": "Extra"}));
            }
        }
        let shown = tab_preview(&mut s, json!({}), &[(&tab, false)]);
        let r = &shown["files"][0];
        assert!(r["reason"] == "does_not_rebuild" && r["detail"].as_str().is_some_and(|d| d.contains(said)), "{said}: {shown}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A tab, a file on disk it records, and a tab below that file: the file is left out and not prepared, so the tab below is asked for what
/// the file holds as saved, not what it would have been written with.
#[test]
fn a_tab_below_a_file_a_tab_records_is_asked_as_that_file_is_saved() {
    let dir = folder("tab-chain");
    let (top, middle, bottom) = (dir.join("top.sc"), dir.join("middle.sc"), dir.join("bottom.sc"));
    save_part(&bottom, "h", "5 mm", &[]);
    linking(&middle, "5 mm", &bottom, true);
    linking(&top, "5 mm", &middle, true);
    let mut s = master(&dir, &[(&top, "Top")], "9 mm");
    s.open_designs.set([&top, &bottom].map(|f| f.display().to_string()));
    let (upper, lower) = (opened(&top), opened(&bottom));
    let shown = tab_preview(&mut s, json!({}), &[(&upper, false), (&lower, false)]);
    let states = ["top.sc", "middle.sc", "bottom.sc"].map(|f| (row(&shown, f)["state"].clone(), row(&shown, f)["reason"].clone()));
    let want = [(json!("ready"), Value::Null), (json!("left_out"), json!("owner_in_tab")), (json!("unchanged"), Value::Null)];
    assert_eq!(states, want, "{shown}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A tab's file as saved still names what it names: with `frame.sc` linking, on disk, the file `door.sc.bak` leads to (a symbolic link
/// to `reference.sc`) and relinked away from it, unsaved, in its tab, `door.sc` is still left out, as its save would replace a backup
/// that the saved `frame.sc` uses; both keep their bytes.
#[cfg(unix)]
#[test]
fn a_backup_the_saved_tab_names_is_kept_whatever_the_tab_names_now() {
    let dir = folder("tab-backup");
    let (door, other, frame, reference) = (dir.join("door.sc"), dir.join("other.sc"), dir.join("frame.sc"), dir.join("reference.sc"));
    for part in [&door, &other, &reference] {
        save_part(part, "h", "5 mm", &[]);
    }
    std::os::unix::fs::symlink(&reference, backup(&door)).unwrap();
    linking(&frame, "5 mm", &reference, true);
    let mut s = master(&dir, &[(&door, "Door"), (&frame, "Frame")], "9 mm");
    s.open_designs.set([frame.display().to_string()]);
    let mut tab = opened(&frame);
    run(&mut tab, "component.relink", json!({"component": "Inner", "path": other}));
    let before = disk(&[door.clone(), reference.clone()]);
    let shown = tab_preview(&mut s, json!({}), &[(&tab, false)]);
    let r = row(&shown, "door.sc");
    assert!(r["reason"] == "open_in_tab" && r["detail"].as_str().is_some_and(|d| d.contains("frame.sc")), "{shown}");
    tab_write(&mut s, json!({}), &shown, &mut [&mut tab]);
    assert_eq!(disk(&[door.clone(), reference.clone()]), before, "the file and the backup the saved frame links keep their bytes");
    let _ = std::fs::remove_dir_all(dir);
}

/// An offered plan's edit goes to the tab previewed, and only while it is the one tab open on its file: a name that leads to that file
/// since the preview (a symbolic link moved) makes a second, and nothing is written or adopted.
#[cfg(unix)]
#[test]
fn a_tab_edit_goes_to_the_tab_previewed_or_to_none() {
    let dir = folder("tab-who");
    let (a, b, alias) = (dir.join("a.sc"), dir.join("b.sc"), dir.join("alias.sc"));
    save_part(&a, "h", "5 mm", &[]);
    std::fs::copy(&a, &b).unwrap();
    std::os::unix::fs::symlink(&a, &alias).unwrap();
    let mut s = master(&dir, &[(&b, "B")], "9 mm");
    let (first, second) = (opened(&alias), opened(&b));
    s.open_designs.set([&alias, &b].map(|f| f.display().to_string()));
    let given = |tabs: [&Session; 2]| tabs.map(|tab| TabSnapshot::of(tab, false).unwrap()).into_iter().collect::<Vec<_>>();
    let mut copy = s.scratch();
    copy.path.clone_from(&s.path);
    let (shown, plan) = copy.preview_link_values(&Caller::current(), &json!({}), &given([&first, &second])).unwrap();
    assert_eq!(row(&shown, "b.sc")["state"], "ready", "{shown}");
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&b, &alias).unwrap();
    s.offer_link_values(plan, given([&first, &second]));
    let done = write_shown(&mut s, json!({}), &shown);
    assert!(done["committed"] == false && s.take_link_value_edits().is_empty(), "{done}");
    assert_eq!((own(&first, "h"), own(&second, "h")), ("5 mm".into(), "5 mm".into()));
    let _ = std::fs::remove_dir_all(dir);
}

/// Two tabs of equal designs, opened through two names that lead to the files the other way round after the preview: the write is the
/// tab previewed's or nobody's, so it gives the new preview and neither tab changes.
#[cfg(unix)]
#[test]
fn a_tab_edit_is_not_made_in_a_tab_two_names_were_swapped_to() {
    let dir = folder("tab-swap");
    let (a, b, one, two) = (dir.join("a.sc"), dir.join("b.sc"), dir.join("one.sc"), dir.join("two.sc"));
    save_part(&a, "h", "5 mm", &[]);
    std::fs::copy(&a, &b).unwrap();
    let point = |name: &Path, to: &Path| {
        let _ = std::fs::remove_file(name);
        std::os::unix::fs::symlink(to, name).unwrap();
    };
    point(&one, &b);
    point(&two, &a);
    let mut s = master(&dir, &[(&b, "B")], "9 mm");
    let (first, second) = (opened(&one), opened(&two));
    s.open_designs.set([&one, &two].map(|f| f.display().to_string()));
    let shown = tab_preview(&mut s, json!({}), &[(&first, false), (&second, false)]);
    point(&one, &a);
    point(&two, &b);
    s.offer_link_values(None, tabs_of(&[(&first, false), (&second, false)]));
    let done = write_shown(&mut s, json!({}), &shown);
    assert!(done["committed"] == false && s.take_link_value_edits().is_empty(), "{done}");
    assert_eq!((own(&first, "h"), own(&second, "h")), ("5 mm".into(), "5 mm".into()));
    let _ = std::fs::remove_dir_all(dir);
}

/// The backup of a tab's file is what that file was: a file this call would replace there, as it or as its backup (the backup of
/// `frame.sc` a symbolic link to `door.sc`), is left out naming the tab, and keeps its bytes.
#[cfg(unix)]
#[test]
fn a_file_a_tabs_backup_leads_to_is_left_out() {
    let dir = folder("tab-own-backup");
    let (door, frame) = (dir.join("door.sc"), dir.join("frame.sc"));
    save_part(&door, "h", "5 mm", &[]);
    save_part(&frame, "h", "5 mm", &[]);
    std::os::unix::fs::symlink(&door, backup(&frame)).unwrap();
    let mut s = master(&dir, &[(&door, "Door"), (&frame, "Frame")], "9 mm");
    s.open_designs.set([frame.display().to_string()]);
    let mut tab = opened(&frame);
    let before = disk(std::slice::from_ref(&door));
    let shown = tab_preview(&mut s, json!({}), &[(&tab, false)]);
    let said = "the backup of `frame.sc`, open in a tab, is this file";
    assert_eq!((&row(&shown, "door.sc")["reason"], &row(&shown, "door.sc")["detail"]), (&json!("open_in_tab"), &json!(said)), "{shown}");
    tab_write(&mut s, json!({}), &shown, &mut [&mut tab]);
    assert_eq!((disk(std::slice::from_ref(&door)), own(&tab, "h")), (before, "9 mm".into()));
    let _ = std::fs::remove_dir_all(dir);
}

/// The files of the drawings of this design and of a tab are kept as their links are, and so is this design's own backup: a file whose
/// save would replace one is left out, and keeps its bytes. A drawing saved between the preview and the write makes a new preview.
#[cfg(unix)]
#[test]
fn drawing_files_and_this_designs_backup_are_kept() {
    for (k, case) in ["this design's drawing", "a tab's drawing", "this design's backup"].into_iter().enumerate() {
        let dir = folder(&format!("kept-{k}"));
        let (door, frame) = (dir.join("door.sc"), dir.join("frame.sc"));
        save_part(&door, "h", "5 mm", &[]);
        save_part(&frame, "h", "5 mm", &[]);
        std::fs::copy(&door, backup(&door)).unwrap();
        let mut s = master(&dir, &[(&door, "Door"), (&frame, "Frame")], "9 mm");
        s.open_designs.set([frame.display().to_string()]);
        let (mut tab, sheet) = (opened(&frame), backup(&door).display().to_string());
        (k == 2).then(|| std::os::unix::fs::symlink(&door, backup(&dir.join("master.sc"))).unwrap());
        let before = disk(std::slice::from_ref(&door));
        let (shown, plan) = s.preview_link_values(&Caller::current(), &json!({}), &tabs_of(&[(&tab, false)])).unwrap();
        match k {
            0 => s.drawing_files.extend([(1, sheet)]),
            1 => tab.drawing_files.extend([(1, sheet)]),
            _ => assert_eq!(row(&shown, "door.sc")["reason"], "open_in_tab", "{case}: {shown}"),
        }
        s.offer_link_values(plan, tabs_of(&[(&tab, false)]));
        let done = write_shown(&mut s, json!({}), &shown);
        assert_eq!((&row(&done, "door.sc")["reason"], &done["committed"]), (&json!("open_in_tab"), &json!(k == 2)), "{case}: {done}");
        assert_eq!(disk(std::slice::from_ref(&door)), before, "{case}");
    }
}

/// A save that would replace a backup holding anything but a design is left out, at the preview and at a later write: behind
/// the backup's name, the drawing file of `frame.sc`, a design the write does not reach; a point cloud; a Render map; a STEP file; and a
/// backup that can't be read. The file and its backup keep their bytes.
#[test]
fn a_backup_that_is_not_a_design_is_never_replaced() {
    let dir = folder("backup-content");
    let (frame, sheet) = (dir.join("frame.sc"), dir.join("frame.scdwg"));
    let mut drawn = save_part(&frame, "h", "5 mm", &[]);
    run(&mut drawn, "drawing.create", json!({"name": "Frame"}));
    run(&mut drawn, "drawing.save_file", json!({"path": sheet}));
    let cases: &[(&str, Option<&[u8]>)] = &[
        ("drawing", Some(&std::fs::read(&sheet).unwrap())),
        ("cloud", Some(b"ply\nformat ascii 1.0\nelement vertex 0\nend_header\n")),
        ("map", Some(b"\x89PNG\r\n\x1a\n")),
        ("step", Some(b"ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n")),
        ("unreadable", None),
        #[cfg(unix)]
        ("dangling", None),
        ("lookup", None),
    ];
    for &(case, bytes) in cases {
        let dir = folder(&format!("backup-content-{case}"));
        let door = dir.join("door.sc");
        save_part(&door, "h", "5 mm", &[]);
        let mut s = master(&dir, &[(&door, "Door")], "9 mm");
        let put = || match (case, bytes) {
            (_, Some(bytes)) => std::fs::write(backup(&door), bytes),
            #[cfg(unix)]
            ("dangling", _) => std::os::unix::fs::symlink(dir.join("gone.sc"), backup(&door)),
            ("lookup", _) => Ok(()).inspect(|()| super::FAIL_LOOKUP.with(|f| f.set(true))),
            _ => std::fs::create_dir(backup(&door)),
        };
        put().unwrap();
        let before = disk(std::slice::from_ref(&door));
        let shown = preview(&mut s, json!({}));
        let said = row(&shown, "door.sc")["detail"].clone();
        assert!(said.as_str().unwrap().starts_with("its backup `door.sc.bak` "), "{case}: {shown}");
        write_shown(&mut s, json!({}), &shown);
        let _ = (std::fs::remove_file(backup(&door)), std::fs::remove_dir(backup(&door)), super::FAIL_LOOKUP.with(|f| f.set(false)));
        let shown = preview(&mut s, json!({}));
        assert_eq!(row(&shown, "door.sc")["state"], "ready", "{case}: {shown}");
        put().unwrap();
        let done = write_shown(&mut s, json!({}), &shown);
        assert_eq!((&row(&done, "door.sc")["state"], &row(&done, "door.sc")["detail"]), (&json!("left_out"), &said), "{case}: {done}");
        assert_eq!(disk(std::slice::from_ref(&door)), before, "{case}");
        assert_eq!(std::fs::read_link(backup(&door)).ok(), (case == "dangling").then(|| dir.join("gone.sc")), "{case}");
    }
    super::FAIL_LOOKUP.with(|f| f.set(false));
}
