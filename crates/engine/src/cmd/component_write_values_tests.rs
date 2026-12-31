use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::{FileFacts, PlacementFacts, Prepared, Request, decide, prepare, publish};
use crate::Session;
use crate::schema::component_write_values::{WriteReason, WriteState};

// The issue's list of reasons, in its order: the test's own, so the expected reason does not come from the code's.
const ORDER: [WriteReason; 13] = [
    WriteReason::Unreadable,
    WriteReason::KeptBodies,
    WriteReason::NotAsRead,
    WriteReason::NamedOtherwise,
    WriteReason::Newer,
    WriteReason::Signed,
    WriteReason::LinksFiles,
    WriteReason::OpenInTab,
    WriteReason::Configuration,
    WriteReason::Conflict,
    WriteReason::NotChosen,
    WriteReason::DoesNotRebuild,
    WriteReason::NotAsPassed,
];
const CONFLICT: usize = 9;
const REBUILD: usize = 11;
const PASSED: usize = 12;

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
                6 => f.links = true,
                7 => f.in_tab = true,
                8 => p.configuration = true,
                10 => f.chosen = false,
                _ => {}
            }
            slot += usize::from(matches!(reason, 1 | 2 | 3 | 8));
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
    let some = |a| [vec![a]].into_iter().chain((0..13).filter(move |b| *b != a).map(move |b| vec![a, b]));
    let pairs: Vec<Vec<usize>> = [vec![]].into_iter().chain((0..13).flat_map(some)).collect();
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
        // A linked backup is the same reason as a tab, with a text of its own; a tab's is said first.
        for in_tab in [false, true].into_iter().filter(|_| case.has(7)) {
            let facts = FileFacts { in_tab, backup_linked: true, ..case.facts(0) };
            let row = &decide(&[facts])[0];
            assert_eq!((row.state, row.reason), case.expected(), "{case:?} {in_tab}: {row:?}");
            let said = if in_tab { "open in a tab: write from there, or close it" } else { "its backup `0.sc.bak` is a file this design links" };
            assert!(row.reason != Some(ORDER[7]) || row.detail.as_deref() == Some(said), "{row:?}");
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
    std::fs::write(backup(&part), b"old").unwrap();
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
    std::fs::write(backup(&door), b"old").unwrap();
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
        assert!(publish(&mut s, plan, &token).unwrap().unwrap().is_err(), "{n}");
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
    assert!(publish(&mut copy, plan, &token).is_err_and(|e| copied.contains("not from a copy") && e.to_string() == copied), "{copied}");
    assert_eq!(disk(std::slice::from_ref(&door)), before);
    // The file changed on disk since it was prepared: its save says so, and it is left alone.
    let was = std::fs::read(&door).unwrap();
    let plan = prepare(&s, &request).unwrap();
    let token = plan.token.clone();
    std::fs::write(&door, b"another program's").unwrap();
    let rows = publish(&mut s, plan, &token).unwrap().unwrap().unwrap_or_else(|_| panic!("it fits"));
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
/// (unchanged) or another value (ready, or stopped by a link with no record). Each file has an old backup already.
fn files(dir: &Path, made: &[Made], kind: usize) -> (Session, Vec<PathBuf>) {
    let mut paths = Vec::new();
    let mut s = Session::default();
    for (i, m) in made.iter().enumerate() {
        let (own, same, other) = KINDS[(kind + i) % KINDS.len()];
        let path = dir.join(format!("{}.sc", (b'a' + i as u8) as char));
        let mut part = Session::default();
        run(&mut part, "parameters.add", json!({"name": "q", "expression": own}));
        run(&mut part, "solid.box", json!({"length": 10, "width": 20, "height": 5, "body_name": "Box"}));
        run(&mut part, "file.save", json!({"path": path}));
        std::fs::write(format!("{}.bak", path.display()), b"an old backup").unwrap();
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

/// Real files, one to three: with a matching preview each ends as previewed; one changed after the preview gets nothing written to any
/// file; one whose save fails is `failed` and the others are saved; Cancel as publishing starts writes nothing and says so; Cancel at each
/// file leaves it and the rest unwritten, with the model as it was. Checked by the files and their backups.
#[test]
fn writing_real_files_ends_each_as_previewed_failed_or_cancelled_and_nothing_on_a_stale_preview() {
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
        let (mut s, paths) = files(&folder(&format!("gen-{n}")), plan, n);
        let before = disk(&paths);
        let shown = preview(&mut s, json!({}));
        assert_eq!(states(&shown), plan.iter().map(|m| expect(m, "ready")).collect::<Vec<_>>(), "{shown}");
        let done = write_shown(&mut s, json!({}), &shown);
        assert_eq!(states(&done), plan.iter().map(|m| expect(m, "saved")).collect::<Vec<_>>(), "{done}");
        for (i, ([bytes, bak], was)) in disk(&paths).into_iter().zip(&before).enumerate() {
            match ready.contains(&i) {
                true => assert!(bytes != was[0] && bak == was[0], "{plan:?} {i}: written, its previous version the backup"),
                false => assert_eq!([bytes, bak], *was, "{plan:?} {i}: untouched"),
            }
        }
        // Each file changed on disk after the preview: nothing is written to any.
        for t in 0..plan.len() {
            let (mut s, paths) = files(&folder(&format!("gen-{n}-stale-{t}")), plan, n);
            let shown = preview(&mut s, json!({}));
            std::fs::write(&paths[t], [std::fs::read(&paths[t]).unwrap(), b" ".to_vec()].concat()).unwrap();
            let before = disk(&paths);
            let done = write_shown(&mut s, json!({}), &shown);
            assert_eq!((&done["committed"], disk(&paths)), (&json!(false), before), "{plan:?} {t}: nothing written");
            assert_eq!(done["preview"], preview(&mut s, json!({}))["preview"], "the new preview");
        }
        // Each ready file's save fails (a folder where its backup goes): it fails alone.
        for &t in &ready {
            let (mut s, paths) = files(&folder(&format!("gen-{n}-fail-{t}")), plan, n);
            std::fs::remove_file(backup(&paths[t])).unwrap();
            std::fs::create_dir_all(backup(&paths[t]).join("in the way")).unwrap();
            let before = disk(&paths);
            let done = write(&mut s, json!({}));
            let expected: Vec<_> = plan.iter().enumerate().map(|(i, m)| if i == t { "failed" } else { expect(m, "saved") }).collect();
            assert_eq!(states(&done), expected, "{done}");
            assert!((0..plan.len()).all(|i| (disk(&paths)[i] == before[i]) == (i == t || plan[i] != Made::Ready)), "{plan:?} {t}");
        }
        // Cancel as publishing starts: nothing is written, and the reply says so.
        let (mut s, paths) = files(&folder(&format!("gen-{n}-start")), plan, n);
        let shown = preview(&mut s, json!({}));
        let (before, doc, steps) = (disk(&paths), s.doc.clone(), s.undo.len());
        super::CANCEL_AT.with(|c| c.set(Some(0)));
        let done = watch(Arc::new(Progress::default()), || write_shown(&mut s, json!({}), &shown));
        super::CANCEL_AT.with(|c| c.set(None));
        assert_eq!((&done["committed"], &done["files"], &done["preview"]), (&json!(false), &json!([]), &Value::Null), "{done}");
        assert_eq!(done["reason"], "cancelled before anything was written");
        assert!(disk(&paths) == before && Arc::ptr_eq(&doc, &s.doc) && s.undo.len() == steps, "{plan:?}");
        // Cancel as the walk reaches each ready file: those before it are saved, it and the rest are cancelled and unwritten. The first is
        // stopped by its own save, as any save is.
        for (k, &at) in ready.iter().enumerate() {
            let (mut s, paths) = files(&folder(&format!("gen-{n}-cancel-{k}")), plan, n);
            let shown = preview(&mut s, json!({}));
            let (before, model) = (disk(&paths), s.model.state());
            super::CANCEL_AT.with(|c| c.set(Some(at + 1)));
            let done = watch(Arc::new(Progress::default()), || write_shown(&mut s, json!({}), &shown));
            super::CANCEL_AT.with(|c| c.set(None));
            assert_eq!(done["committed"], true, "{done}");
            assert!(Arc::ptr_eq(&model, &s.model.state()), "recording a read evaluates nothing");
            for &i in &ready {
                assert_eq!(states(&done)[i], if i < at { "saved" } else { "cancelled" }, "{plan:?} {k}: {done}");
                assert_eq!(disk(&paths)[i] == before[i], i >= at, "{plan:?} {k} {i}");
                let name = paths[i].file_name().unwrap().to_str().unwrap();
                assert_eq!(link(&s, name).file_sha256, Some(digest(&paths[i])), "recorded");
            }
        }
    }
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
    for value in ["7 mm", "9 mm"] {
        run(&mut s, "parameters.change", json!({"name": "value", "expression": value}));
        let before = disk(&[plain.clone(), packed.clone()]);
        assert_eq!(states(&write(&mut s, json!({}))), ["saved", "saved"]);
        assert_eq!((container(&plain), container(&packed)), (false, true), "each keeps its format");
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
    // A formula that already agrees beside a changed input: the input is written, the formula stays one.
    run(&mut s, "component.link_parameters", json!({"component": "Formula", "set": {"w": "value - 1 mm", "h": "value"}}));
    assert_eq!(row(&write(&mut s, json!({"component": "Formula"})), "formula.sc")["state"], "saved");
    assert_eq!(opened(&formula).doc.param("h").map(|p| p.expr.as_str()), Some("w + 1 mm"));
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

/// A signed design, one with links of its own and one whose drawing shows another design are left out and untouched, their sibling is
/// written; a part made from memory links no file. A design saved over a file it links is never one of its own rows.
#[test]
fn a_signed_design_one_with_links_and_the_masters_own_file_are_not_written() {
    let dir = folder("left-out");
    let [signed, linking, step, drawn, leaf, own] = ["signed.sc", "linking.sc", "step.sc", "drawn.sc", "leaf.sc", "own.sc"].map(|f| dir.join(f));
    for path in [&signed, &leaf, &own] {
        save_part(path, "h", "5 mm", &[]);
    }
    // Signature records that can't be read are signature records.
    let mut container = zip::ZipWriter::new_append(std::fs::File::options().read(true).write(true).open(&signed).unwrap()).unwrap();
    container.start_file("provenance/log.cbor", zip::write::SimpleFileOptions::default()).unwrap();
    container.finish().unwrap();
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
    // The leaf holds a component made from memory, which names no file.
    let mut part = opened(&leaf);
    let memory = solidcraft_doc::DesignLink { path: String::new(), ..Default::default() };
    part.doc_mut().links.insert(7, memory);
    run(&mut part, "file.save", json!({}));
    let parts = [(&signed, "Signed"), (&linking, "Linking"), (&step, "Step"), (&drawn, "Drawn"), (&leaf, "Leaf"), (&own, "Own")];
    let mut s = master(&dir, &parts.map(|(path, name)| (path.as_path(), name)), "7 mm");
    // Save refuses a design over a file it links, so the file gets there as a copy does it.
    let aside = dir.join("aside.sc");
    run(&mut s, "file.save_as", json!({"path": aside}));
    std::fs::copy(&aside, &own).unwrap();
    s.path = Some(own.display().to_string());
    let untouched = [signed, linking, step, drawn, own];
    let before = disk(&untouched);
    let done = write(&mut s, json!({}));
    assert_eq!(done["files"].as_array().unwrap().len(), 5, "never its own row: {done}");
    for (file, why) in [("signed.sc", "signed"), ("linking.sc", "links_files"), ("step.sc", "links_files"), ("drawn.sc", "links_files")] {
        assert_eq!(row(&done, file)["reason"], why, "{done}");
    }
    assert_eq!((&row(&done, "leaf.sc")["state"], disk(&untouched)), (&json!("saved"), before), "{done}");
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
            0 => std::fs::write(backup(&far), b"old").unwrap(),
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
    std::fs::write(backup(&far), b"old").unwrap();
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
