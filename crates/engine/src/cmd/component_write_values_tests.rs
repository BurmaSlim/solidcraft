use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::{Caller, FileFacts, PlacementFacts, Plan, Prepared, Request, decide, prepare, publish};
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
    let (reply, plan) = std::thread::spawn(move || copy.preview_link_values(&caller, &asked)).join().unwrap().unwrap();
    let plan = plan.unwrap();
    assert!(reply["preview"] == plan.token && plan.is_current(s), "made on a copy, it fits the design: {reply}");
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
        s.offer_link_values(plan);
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
        // Each ready file's save fails (a folder where its backup goes): it fails alone.
        for &t in &ready {
            both_ways(&folder(&format!("gen-{n}-fail-{t}")), plan, n, &|s, paths, offered| {
                std::fs::remove_file(backup(&paths[t])).unwrap();
                std::fs::create_dir_all(backup(&paths[t]).join("in the way")).unwrap();
                let before = disk(paths);
                let seen = shown(s, offered);
                let done = write_shown(s, json!({}), &seen);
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
        s.offer_link_values(plan);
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
        assert!(!plan.is_current(&s), "{what}");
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
    assert!(plan.is_current(&s));
    assert_eq!(super::ASKED.with(|a| a.borrow().1.len()), candidates.len(), "one question each");
    std::fs::write(dir.join("missing.sc"), b"there now").unwrap();
    assert!(!plan.is_current(&s), "one that could not be read");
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
    s.offer_link_values(plan);
    assert!(s.scratch().offered_link_values.is_none(), "a copy has none");
    assert_eq!(states(&run(&mut s, "component.write_link_values", token)), ["saved", "unchanged", "left_out"]);
    let plan = planned(&s, &json!({}));
    s.offer_link_values(plan);
    s.replace_design(Session::default());
    assert!(s.offered_link_values.is_none(), "nor has another design in its place");
    let plan = planned(&opened(&master), &json!({}));
    s.offer_link_values(plan);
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
            solidcraft_doc::progress::watch_nested(progress, || copy.preview_link_values(&caller, &given)).map_err(|e| e.to_string())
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
    std::thread::spawn(move || tx.send(copy.preview_link_values(&caller, &json!({})).map(|(reply, _)| reply).map_err(|e| e.to_string())));
    rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the preview ended").unwrap()
}

/// A file with links of its own is written at the passed value, its link inside following; no file below it is written, moved or made,
/// in a preview or a write. A file below that changes after the preview gives the file another design, so that preview writes nothing.
#[test]
fn a_file_with_links_of_its_own_is_written_and_nothing_below_it_is_touched() {
    let dir = folder("below");
    let below = dir.join("below");
    std::fs::create_dir_all(&below).unwrap();
    let (leaf, low, mid) = (below.join("leaf.sc"), below.join("low.sc"), dir.join("mid.sc"));
    save_part(&leaf, "h", "5 mm", &[]);
    linking(&low, "6 mm", &leaf, true);
    linking(&mid, "7 mm", &low, true);
    let mut s = master(&dir, &[(&mid, "Mid")], "11 mm");
    let untouched = tree(&below);
    let before = tree(&dir);
    let shown = preview(&mut s, json!({}));
    assert_eq!((states(&shown), tree(&dir)), (vec!["ready"], before), "a preview makes nothing: {shown}");
    // The leaf changes after the preview: the mid file's design changes with it, and the preview writes nothing.
    let leaf_bytes = std::fs::read(&leaf).unwrap();
    let other = folder("below-other").join("leaf.sc");
    save_part(&other, "h", "5.5 mm", &[]);
    std::fs::copy(&other, &leaf).unwrap();
    let stale = write_shown(&mut s, json!({}), &shown);
    assert_eq!(stale["committed"], false, "{stale}");
    std::fs::write(&leaf, &leaf_bytes).unwrap();
    let untouched_now = tree(&below);
    let done = write(&mut s, json!({}));
    assert_eq!(states(&done), ["saved"], "{done}");
    assert_eq!(tree(&below), untouched_now, "nothing below is written, moved or made");
    assert_eq!(untouched.len(), untouched_now.len());
    let beside: std::collections::BTreeSet<_> = tree(&dir).into_iter().map(|(path, _)| path).filter(|p| !p.starts_with(&below)).collect();
    assert_eq!(beside, ["master.sc", "mid.sc", "mid.sc.bak"].map(|f| dir.join(f)).into(), "the file written and its backup only");
    let written = opened(&mid);
    let inner = written.doc.links.values().next().unwrap();
    assert_eq!(inner.parameters.get("h").map(String::as_str), Some("11 mm"), "its link inside followed");
    let _ = std::fs::remove_dir_all(dir);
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

/// A loop of links, made by a copy since Save and Insert Design refuse to make one, ends: a file linking itself, the master, a sibling
/// linking it back, three files. Each is left out by the first guard its files meet: the loop itself for a file linking itself; for the
/// others the copy leaves the record of the link that closes the loop stale, which is asked first. A loop whose closing link is not
/// driven is not followed: the file is written. One read back from a file saved without its linked bodies ends as well.
#[test]
fn a_loop_of_links_ends() {
    let dir = folder("loops");
    let p = |n: &str| dir.join(n);
    // The master links `top` while it is a plain part; `closing` is then copied over `over`, and the master's record follows the copy.
    let case = |top: &str, closing: &str, over: &str| {
        let mut s = master(&dir, &[(&p(top), "Top")], "11 mm");
        std::fs::copy(p(closing), p(over)).unwrap();
        record_now(&mut s, &p(top));
        ends(&s)["files"][0].clone()
    };
    let stale = "keeps its bodies: changed since this design last read it";
    save_part(&p("a.sc"), "h", "5 mm", &[]);
    linking(&p("a-closing.sc"), "6 mm", &p("a.sc"), true);
    save_part(&p("d.sc"), "h", "5 mm", &[]);
    linking(&p("c.sc"), "6 mm", &p("d.sc"), true);
    linking(&p("d-closing.sc"), "7 mm", &p("c.sc"), true);
    save_part(&p("g.sc"), "h", "5 mm", &[]);
    linking(&p("f.sc"), "6 mm", &p("g.sc"), true);
    linking(&p("e.sc"), "7 mm", &p("f.sc"), true);
    linking(&p("g-closing.sc"), "8 mm", &p("e.sc"), true);
    for (top, closing, over, said) in [
        ("a.sc", "a-closing.sc", "a.sc", "component link cycle"),
        ("c.sc", "d-closing.sc", "d.sc", stale),
        ("e.sc", "g-closing.sc", "g.sc", "keeps its bodies: its design links back to this one"),
    ] {
        let row = case(top, closing, over);
        let detail = row["detail"].as_str().unwrap_or_default().replace(&format!("{}/", dir.display()), "");
        assert_eq!(row["reason"], "does_not_rebuild", "{top}: {row}");
        assert!(said.split(": ").all(|part| detail.contains(part)), "{top}: {detail}");
    }
    // Through the master: it is in the loop as its file.
    save_part(&p("m.sc"), "h", "5 mm", &[]);
    linking(&p("b.sc"), "6 mm", &p("m.sc"), true);
    let mut m = Session::default();
    run(&mut m, "parameters.add", json!({"name": "value", "expression": "11 mm"}));
    run(&mut m, "component.insert_design", json!({"path": p("b.sc"), "name": "B", "parameter_expressions": {"h": "value"}}));
    run(&mut m, "file.save", json!({"path": p("m-closing.sc")}));
    std::fs::copy(p("m-closing.sc"), p("m.sc")).unwrap();
    let row = ends(&opened(&p("m.sc")))["files"][0].clone();
    assert!(row["reason"] == "does_not_rebuild" && row["detail"].as_str().is_some_and(|d| d.contains("changed since")), "{row}");
    // A loop whose closing link passes nothing is not followed.
    save_part(&p("y.sc"), "h", "5 mm", &[]);
    let mut y = Session::default();
    run(&mut y, "parameters.add", json!({"name": "h", "expression": "6 mm"}));
    run(&mut y, "component.insert_design", json!({"path": p("y.sc"), "name": "Itself"}));
    run(&mut y, "file.save", json!({"path": p("y-closing.sc")}));
    let row = case("y.sc", "y-closing.sc", "y.sc");
    assert_eq!(row["state"], "ready", "{row}");
    // A file linking itself, saved without its linked bodies: reading them back ends.
    save_part(&p("l.sc"), "h", "5 mm", &[]);
    linking(&p("l-closing.sc"), "6 mm", &p("l.sc"), false);
    let row = case("l.sc", "l-closing.sc", "l.sc");
    assert_eq!(row["state"], "left_out", "{row}");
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
    std::fs::write(backup(&driven), b"old").unwrap();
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
    assert_eq!(states(&preview(&mut s, json!({}))), ["ready"]);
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

/// A file below outside the caller's folders leaves the file out with the refusal; the file is not read.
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
    assert_eq!(states(&preview(&mut s, json!({}))), ["ready"], "a caller that may read it");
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
