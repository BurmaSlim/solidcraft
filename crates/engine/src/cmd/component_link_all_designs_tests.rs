use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::Session;

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id} {p}: {e}"))
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("solidcraft-all-designs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A link of a design: the file, its component's name, by name, kept names and expressions.
struct Link<'a>(&'a str, &'a str, bool, &'a [&'a str], &'a [(&'a str, &'a str)]);

/// A design at `dir/file` with the user parameters `params` (name, expression), a box, and `links`; saved there.
fn design(dir: &Path, file: &str, params: &[(&str, &str)], links: &[Link]) -> Session {
    let mut s = Session::default();
    for (name, expression) in params {
        run(&mut s, "parameters.add", json!({"name": name, "expression": expression}));
    }
    run(&mut s, "solid.box", json!({"length": 10, "width": 10, "height": 10, "body_name": "Box"}));
    run(&mut s, "file.save", json!({"path": dir.join(file)}));
    for Link(file, name, by_name, keep, set) in links {
        run(&mut s, "component.insert_design", json!({"path": dir.join(file), "name": name}));
        let set: BTreeMap<_, _> = set.iter().copied().collect();
        run(&mut s, "component.link_parameters", json!({"component": name, "by_name": by_name, "keep": keep, "set": set}));
    }
    run(&mut s, "file.save", json!({"path": dir.join(file)}));
    s
}

/// The design at `path`, changed by `change` and written to `to` as a plain design file.
fn rewrite(path: &Path, to: &Path, change: impl FnOnce(&mut solidcraft_doc::Document)) {
    let mut doc = solidcraft_io::read_design(&std::fs::read(path).unwrap()).unwrap();
    change(&mut doc);
    std::fs::write(to, solidcraft_io::write_design(&doc).unwrap()).unwrap();
}

fn list(s: &mut Session, p: Value) -> Value {
    run(s, "parameters.all_designs", p)
}

/// The placement at `chain` (component names from this design).
fn place(reply: &Value, chain: &[&str]) -> usize {
    let mut at = 0;
    for name in chain {
        let places = reply["placements"].as_array().unwrap();
        at = places.iter().position(|p| p["parent"] == json!(at) && p["name"] == json!(name)).unwrap_or_else(|| panic!("{chain:?} in {reply}"));
    }
    at
}

fn rows<'a>(reply: &'a Value, name: &str) -> Vec<&'a Value> {
    reply["rows"].as_array().unwrap().iter().filter(|r| r["name"] == json!(name)).collect()
}

/// Every file's bytes and modification time.
fn disk(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| (e.path(), (std::fs::read(e.path()).unwrap(), e.metadata().unwrap().modified().unwrap())))
        .collect()
}

#[test]
fn the_range_box_passes_its_width_through_every_level_and_a_door_keeps_its_travel() {
    let dir = folder("range-box");
    design(&dir, "door.sc", &[("box_w", "400 mm"), ("door_travel", "90 deg")], &[]);
    design(&dir, "main_box.sc", &[("box_w", "500 mm")], &[Link("door.sc", "door", true, &[], &[])]);
    let mut s = design(&dir, "range_box.sc", &[("box_w", "600 mm")], &[Link("main_box.sc", "main_box", true, &[], &[])]);
    let before = (serde_json::to_string(&*s.doc).unwrap(), s.undo.len(), s.redo.len(), disk(&dir));
    let reply = list(&mut s, json!({}));
    // Nothing changed: the design, its history, and every file's bytes and time.
    assert_eq!(before, (serde_json::to_string(&*s.doc).unwrap(), s.undo.len(), s.redo.len(), disk(&dir)));
    let (main, door) = (place(&reply, &["main_box"]), place(&reply, &["main_box", "door"]));
    let width = rows(&reply, "box_w");
    assert_eq!(width.len(), 1, "{reply}");
    assert_eq!((&width[0]["defined_in"], &width[0]["value"], &width[0]["passed_to"]), (&json!(0), &json!(600.0), &json!([main, door])));
    let travel = rows(&reply, "door_travel");
    assert_eq!(
        (travel.len(), &travel[0]["defined_in"], &travel[0]["value"], &travel[0]["state"]),
        (1, &json!(door), &json!(90.0), &json!("current"))
    );
    // Used where it is defined and where it is passed: each design's box reads nothing.
    assert_eq!(width[0]["used_by"].as_array().unwrap().len(), 3);
    // The filters.
    assert!(list(&mut s, json!({"filter": "TRAVEL"}))["rows"].as_array().unwrap().iter().all(|r| r["name"] == json!("door_travel")));
    assert_eq!(rows(&list(&mut s, json!({"passed_only": true})), "door_travel").len(), 0);
    // On a copy, which has no file, the links still resolve from the design's folder.
    let mut copy = s.scratch();
    assert!(copy.path.is_none());
    assert_eq!(list(&mut copy, json!({})), reply);
}

#[test]
fn two_placements_of_one_file_set_by_expressions_are_two_rows() {
    let dir = folder("two-placements");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    let links = [
        Link("part.sc", "A", false, &[], &[("h", "20 mm")]),
        Link("part.sc", "B", false, &[], &[("h", "w * 2")]),
        Link("part.sc", "C", false, &[], &[]),
    ];
    let mut s = design(&dir, "master.sc", &[("w", "15 mm")], &links);
    // A plain value given to the link.
    run(&mut s, "component.set_link_parameters", json!({"component": "C", "parameters": {"h": "12 mm"}}));
    let reply = list(&mut s, json!({}));
    let h = rows(&reply, "h");
    let at = |r: &Value| (r["defined_in"].as_u64().unwrap() as usize, r["value"].clone(), r["set_by"].clone());
    let mut found: Vec<_> = h.iter().map(|r| at(r)).collect();
    found.sort_by_key(|f| f.0);
    assert_eq!(
        found,
        [
            (place(&reply, &["A"]), json!(20.0), json!({"placement": 0, "expression": "20 mm"})),
            (place(&reply, &["B"]), json!(30.0), json!({"placement": 0, "expression": "w * 2"})),
            (place(&reply, &["C"]), json!(12.0), json!({"placement": 0, "expression": "12 mm"}))
        ]
    );
}

#[test]
fn a_placement_that_keeps_its_own_value_says_why() {
    let dir = folder("kept");
    design(&dir, "part.sc", &[("box_w", "400 mm"), ("t", "5 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[("box_w", "600 mm"), ("t", "30 deg")], &[Link("part.sc", "P", true, &["box_w"], &[])]);
    let reply = list(&mut s, json!({}));
    let p = place(&reply, &["P"]);
    for (name, why, own) in [("box_w", "its link keeps its own value", 400.0), ("t", "expected a length", 5.0)] {
        let found = rows(&reply, name);
        let master = found.iter().find(|r| r["defined_in"] == json!(0)).unwrap();
        assert_eq!(master["kept_own_in"][0]["placement"], json!(p), "{name}: {reply}");
        assert!(master["kept_own_in"][0]["why"].as_str().unwrap().contains(why), "{name}: {reply}");
        assert_eq!(master["passed_to"], json!([]));
        let child = found.iter().find(|r| r["defined_in"] == json!(p)).unwrap();
        assert_eq!(child["value"], json!(own));
    }
}

#[test]
fn a_file_changed_since_it_was_read_is_never_current_nor_anything_below_it() {
    let dir = folder("changed");
    design(&dir, "leaf.sc", &[("h", "4 mm")], &[]);
    design(&dir, "mid.sc", &[("h", "5 mm")], &[Link("leaf.sc", "L", true, &[], &[])]);
    let mut s = design(&dir, "master.sc", &[("h", "6 mm")], &[Link("mid.sc", "M", true, &[], &[])]);
    design(&dir, "mid.sc", &[("h", "5 mm"), ("extra", "1 mm")], &[Link("leaf.sc", "L", true, &[], &[])]);
    let reply = list(&mut s, json!({}));
    let (m, l) = (place(&reply, &["M"]), place(&reply, &["M", "L"]));
    assert_eq!(
        (&reply["placements"][0]["state"], &reply["placements"][m]["state"], &reply["placements"][l]["state"]),
        (&json!("current"), &json!("changed_since_read"), &json!("changed_since_read"))
    );
    assert_eq!(rows(&reply, "extra")[0]["state"], json!("changed_since_read"));
    // The row of this design is current; the placements it is passed to say they are not.
    assert_eq!((&rows(&reply, "h")[0]["state"], &rows(&reply, "h")[0]["passed_to"]), (&json!("current"), &json!([m, l])));
}

#[test]
fn bodies_an_edit_could_not_drive_are_not_current_and_an_older_digest_of_the_same_file_is() {
    let dir = folder("kept-bodies");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[("w", "15 mm")], &[Link("part.sc", "P", false, &[], &[("h", "w * 2")])]);
    let comp = *s.doc.links.keys().next().unwrap();
    let state = |s: &mut Session| {
        let reply = list(s, json!({}));
        (reply["placements"][place(&reply, &["P"])]["state"].clone(), rows(&reply, "h")[0]["state"].clone())
    };
    assert_eq!(state(&mut s), (json!("current"), json!("current")));
    // The file's digest as an older version kept it: the same file.
    let bytes = std::fs::read(dir.join("part.sc")).unwrap();
    std::sync::Arc::make_mut(&mut s.doc).links.get_mut(&comp).unwrap().file_sha256 = Some(solidcraft_doc::DesignLink::file_digest(&bytes));
    assert_eq!(state(&mut s), (json!("current"), json!("current")));
    // Its bodies made with another value than `w * 2` gives, as when an edit of `w` found the file gone.
    std::sync::Arc::make_mut(&mut s.doc).links.get_mut(&comp).unwrap().parameters.insert("h".into(), "7 mm".into());
    assert_eq!(state(&mut s), (json!("changed_since_read"), json!("changed_since_read")));
    // A value that doesn't work out is not current.
    let param = solidcraft_doc::Param { name: "bad".into(), expr: "nope + 1 mm".into(), unit: "mm".into(), comment: String::new(), model: false };
    std::sync::Arc::make_mut(&mut s.doc).params.push(param);
    let bad = list(&mut s, json!({}));
    assert_eq!((&rows(&bad, "bad")[0]["state"], &rows(&bad, "bad")[0]["value"]), (&json!("not_worked_out"), &Value::Null));
}

#[test]
fn a_rule_its_link_switches_off_keeps_no_value_passed_by_name() {
    let dir = folder("rule-off");
    let mut part = Session::default();
    run(&mut part, "parameters.add", json!({"name": "mode", "expression": "1"}));
    run(&mut part, "parameters.add", json!({"name": "width", "expression": "10 mm"}));
    run(&mut part, "solid.box", json!({"length": 10, "width": "width", "height": 10, "body_name": "Box"}));
    run(&mut part, "config.configure", json!({"params": ["mode", "width"]}));
    run(&mut part, "config.row", json!({"name": "One", "values": {"mode": "1", "width": "10 mm"}}));
    let when = json!({"type": "parameter", "parameter": "mode", "operator": "eq", "expression": "1"});
    let rule =
        json!({"id": "wide", "name": "Wide", "condition": when, "effect": {"type": "drive_parameter", "parameter": "width", "expression": "50 mm"}});
    run(&mut part, "config.rule", json!({"rule": rule}));
    run(&mut part, "file.save", json!({"path": dir.join("part.sc")}));
    let mut s = design(&dir, "master.sc", &[("mode", "0"), ("width", "20 mm")], &[]);
    run(&mut s, "component.insert_design", json!({"path": dir.join("part.sc"), "name": "P", "configuration": "One"}));
    run(&mut s, "component.link_parameters", json!({"component": "P", "by_name": true, "keep": [], "set": {}}));
    // The link gives `mode` 0, so the rule its configuration matched no longer drives `width`: the link passes it.
    let reply = list(&mut s, json!({}));
    let width = rows(&reply, "width");
    assert_eq!((width.len(), &width[0]["passed_to"], &width[0]["kept_own_in"]), (1, &json!([place(&reply, &["P"])]), &json!([])), "{reply}");
}

#[test]
fn a_plain_value_above_leaves_the_bodies_inside_as_saved() {
    let dir = folder("plain-above");
    design(&dir, "leaf.sc", &[("h", "4 mm")], &[]);
    design(&dir, "mid.sc", &[("h", "10 mm")], &[Link("leaf.sc", "L", true, &[], &[])]);
    let mut s = design(&dir, "master.sc", &[], &[Link("mid.sc", "M", false, &[], &[])]);
    run(&mut s, "component.set_link_parameters", json!({"component": "M", "parameters": {"h": "20 mm"}}));
    // The middle design is built with 20 mm, and nothing inside it is driven: the leaf keeps the bodies of the 10 mm it was saved with.
    let reply = list(&mut s, json!({}));
    let state = |chain: &[&str]| reply["placements"][place(&reply, chain)]["state"].clone();
    assert_eq!((state(&["M"]), state(&["M", "L"])), (json!("current"), json!("changed_since_read")), "{reply}");
}

#[test]
fn links_to_step_files_take_nothing_from_the_links_a_listing_follows() {
    let dir = folder("step-links");
    design(&dir, "part.sc", &[("h", "1 mm")], &[]);
    design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    let mut s = placed(&dir, 1);
    let doc = std::sync::Arc::make_mut(&mut s.doc);
    let step = solidcraft_doc::DesignLink { path: "part.step".into(), step_names: Some(Default::default()), ..doc.links[&u64::MAX].clone() };
    doc.links.extend((0..100_000).map(|i| (1_000_000 + i, step.clone())));
    // The design link after them is still followed.
    let reply = list(&mut s, json!({}));
    assert_eq!((rows(&reply, "h").len(), &reply["truncated"]), (2, &json!(false)), "{}", reply["why"]);
}

#[test]
fn a_file_placed_many_times_has_its_digests_worked_out_once() {
    let dir = folder("digests");
    design(&dir, "part.sc", &[("h", "1 mm")], &[]);
    design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    super::super::DIGESTS.with(|d| d.set(0));
    let reply = list(&mut placed(&dir, 500), json!({}));
    assert_eq!((reply["placements"].as_array().unwrap().len(), super::super::DIGESTS.with(std::cell::Cell::get)), (502, 1));
    // A design of a megabyte: placed 500 times as it is, it is listed; given a value each time, each copies it, which is more work.
    let text = |i| solidcraft_doc::text_params::TextParam { name: format!("t{i}"), text: "x".repeat(4000), comment: String::new(), built: false };
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| doc.text_params = (0..250).map(text).collect());
    assert_eq!(list(&mut placed(&dir, 500), json!({}))["placements"].as_array().unwrap().len(), 502);
    let mut given = placed(&dir, 500);
    std::sync::Arc::make_mut(&mut given.doc).links.values_mut().for_each(|l| _ = l.parameters.insert("h".into(), "2 mm".into()));
    let reply = list(&mut given, json!({}));
    assert!(reply["why"] == json!("the designs take more work to list than one listing does") && reply["placements"].as_array().unwrap().len() < 100);
}

#[test]
fn a_long_unit_placed_many_times_is_counted_in_the_reply() {
    let dir = folder("long-unit");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| doc.params.iter_mut().for_each(|p| p.unit = format!("mm{}", " ".repeat(1 << 20))));
    let reply = list(&mut placed(&dir, 40), json!({}));
    assert_eq!(reply["truncated"], json!(true), "{}", reply["why"]);
    assert!(serde_json::to_vec(&reply).unwrap().len() < (40 << 20));
}

#[test]
fn a_name_newly_matched_by_a_link_that_recorded_no_units_is_not_current() {
    let dir = folder("new-match");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[], &[Link("part.sc", "Q", true, &[], &[])]);
    let comp = *s.doc.links.keys().next().unwrap();
    std::sync::Arc::make_mut(&mut s.doc).links.get_mut(&comp).unwrap().parameter_units.clear();
    let state = |s: &mut Session| {
        let reply = list(s, json!({}));
        reply["placements"][place(&reply, &["Q"])]["state"].clone()
    };
    assert_eq!(state(&mut s), json!("current"));
    // This design gains `h`, which the link takes by name: its bodies were made with the file's own.
    let param = solidcraft_doc::Param { name: "h".into(), expr: "12 mm".into(), unit: "mm".into(), comment: String::new(), model: false };
    std::sync::Arc::make_mut(&mut s.doc).params.push(param);
    assert_eq!(state(&mut s), json!("changed_since_read"));
}

#[test]
fn a_value_its_link_replaces_reads_no_measured_dimension_and_one_it_leaves_still_does() {
    let dir = folder("measured");
    let mut part = Session::default();
    run(&mut part, "sketch.create", json!({"plane": "XY", "name": "Gauge"}));
    run(&mut part, "sketch.line", json!({"points": [[0, 0], [5, 0]]}));
    run(&mut part, "sketch.dimension", json!({"entities": ["l1"], "driven": true, "name": "gauge"}));
    run(&mut part, "sketch.finish", json!({}));
    run(&mut part, "parameters.add", json!({"name": "b", "expression": "gauge + 1 mm"}));
    run(&mut part, "parameters.add", json!({"name": "c", "expression": "gauge + 2 mm"}));
    run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": 10, "body_name": "Box"}));
    run(&mut part, "file.save", json!({"path": dir.join("part.sc")}));
    // A long name that reads a thousand measured values, each once.
    let long = "L".repeat(64 << 10);
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| {
        let param = |name: String, expr: String| solidcraft_doc::Param { name, expr, unit: "mm".into(), comment: String::new(), model: false };
        doc.params.extend((0..1000).map(|i| param(format!("u{i}"), format!("gauge * {i}"))));
        doc.params.push(param(long.clone(), (0..1000).map(|i| format!("u{i}")).collect::<Vec<_>>().join(" + ")));
    });
    let mut s = design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[("b", "7 mm")])]);
    let reply = list(&mut s, json!({}));
    assert_eq!((&rows(&reply, "b")[0]["state"], &rows(&reply, "b")[0]["value"]), (&json!("current"), &json!(7.0)), "{reply}");
    assert_eq!((&rows(&reply, "c")[0]["state"], &rows(&reply, "c")[0]["value"]), (&json!("not_worked_out"), &Value::Null), "{reply}");
    assert_eq!((rows(&reply, &long).len(), &rows(&reply, &long)[0]["state"]), (1, &json!("not_worked_out")));
    // A hundred thousand unnamed constraints, scanned for the uses of each of five thousand more parameters: work enough to stop.
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| {
        for f in &mut doc.features {
            if let solidcraft_doc::FeatureKind::Sketch { sketch, .. } = &mut f.kind {
                let c = solidcraft_sketch::Constraint { param: None, driven: false, driven_param: None, ..sketch.constraints[0].clone() };
                sketch.constraints.extend(std::iter::repeat_n(c, 100_000));
            }
        }
        let param = |i| solidcraft_doc::Param { name: format!("v{i}"), expr: "1 mm".into(), unit: "mm".into(), comment: String::new(), model: false };
        doc.params.extend((0..5000).map(param));
    });
    let started = std::time::Instant::now();
    assert_eq!(list(&mut s, json!({}))["why"], json!("the designs take more work to list than one listing does"));
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
}

#[test]
fn a_listing_asks_for_no_file_once_one_is_past_what_it_keeps() {
    let dir = folder("cap");
    ["a.sc", "b.sc", "c.sc"].iter().for_each(|file| _ = design(&dir, file, &[("h", "1 mm")], &[]));
    let links = [Link("a.sc", "A", false, &[], &[]), Link("b.sc", "B", false, &[], &[]), Link("c.sc", "C", false, &[], &[])];
    let mut s = design(&dir, "master.sc", &[], &links);
    let bytes = std::fs::read(dir.join("a.sc")).unwrap();
    let one = bytes.len() + solidcraft_io::design_expanded_size(&bytes) as usize;
    super::super::LISTED_BYTES.with(|b| b.set(Some(one + one / 2)));
    super::super::ASKED.with(|a| *a.borrow_mut() = (None, Vec::new()));
    let reply = list(&mut s, json!({}));
    let asked = super::super::ASKED.with(|a| std::mem::take(&mut *a.borrow_mut()).1);
    super::super::LISTED_BYTES.with(|b| b.set(None));
    // One file is kept; the next expands past what is left and is cut off, which ends the listing: the last is only named (its real
    // path), never stamped or read, the two asks a file read has more.
    let states: Vec<_> = reply["placements"].as_array().unwrap().iter().map(|p| (p["name"].clone(), p["state"].clone())).collect();
    assert_eq!(states[1..], [(json!("A"), json!("current")), (json!("B"), json!("truncated"))], "{reply}");
    let times = |file: &str| asked.iter().filter(|f| f.ends_with(file)).count();
    assert_eq!((times("a.sc"), times("b.sc"), &reply["truncated"]), (times("c.sc") + 2, times("c.sc") + 2, &json!(true)), "{asked:?}");
}

/// `dir/master.sc`, which places one design file, with `n` more placements of it, each its own component and import feature.
fn placed(dir: &Path, n: u64) -> Session {
    let mut doc = solidcraft_io::read_design(&std::fs::read(dir.join("master.sc")).unwrap()).unwrap();
    let (comp, link) = doc.links.iter().next().map(|(c, l)| (*c, l.clone())).unwrap();
    let component = doc.components.iter().find(|c| c.id == comp).unwrap().clone();
    let feature = doc.feature(link.feature).unwrap().clone();
    for i in 0..n {
        let id = u64::MAX - i;
        doc.components.push(solidcraft_doc::Component { id, name: format!("P{i}"), ..component.clone() });
        doc.features.push(solidcraft_doc::Feature { id, component: id, ..feature.clone() });
        doc.links.insert(id, solidcraft_doc::DesignLink { feature: id, ..link.clone() });
    }
    Session { doc: std::sync::Arc::new(doc), path: Some(dir.join("master.sc").display().to_string()), ..Session::default() }
}

#[test]
fn a_design_placing_one_file_a_hundred_thousand_times_is_listed_to_its_limit() {
    let dir = folder("wide");
    design(&dir, "part.sc", &[("h", "1 mm")], &[]);
    design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    let mut s = placed(&dir, 100_000);
    let started = std::time::Instant::now();
    let reply = list(&mut s, json!({}));
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    // Each placement a file of its own, none there: past 2,000 files one node stands for the rest, and the reply names none of them.
    let doc = std::sync::Arc::make_mut(&mut s.doc);
    doc.links.values_mut().enumerate().for_each(|(i, l)| l.path = format!("{}{i}.sc", "n".repeat(200)));
    let missing = list(&mut s, json!({}));
    assert!(missing["files"].as_array().unwrap().len() <= 2002 && serde_json::to_vec(&missing).unwrap().len() < 4 << 20);
    // A hundred thousand numbers and as many texts in this design are told apart in one pass.
    let param =
        |i: usize| solidcraft_doc::Param { name: format!("n{i}"), expr: "1 mm".into(), unit: "mm".into(), comment: String::new(), model: false };
    let text = |i: usize| solidcraft_doc::text_params::TextParam { name: format!("t{i}"), text: "x".into(), comment: String::new(), built: false };
    let mixed = std::sync::Arc::make_mut(&mut s.doc);
    (mixed.params, mixed.text_params) = ((0..100_000).map(param).collect(), (0..100_000).map(text).collect());
    let started = std::time::Instant::now();
    assert_eq!(list(&mut s, json!({}))["truncated"], json!(true));
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    // Cut off by whichever limit comes first: the placements, or the work of reading each.
    let placements = reply["placements"].as_array().unwrap().len();
    assert!(reply["truncated"] == json!(true) && (1000..=10_000).contains(&placements), "{placements} {}", reply["why"]);
}

#[test]
fn a_missing_file_a_loop_a_refused_name_and_a_design_too_deep_are_each_one_row() {
    let dir = folder("problems");
    design(&dir, "gone.sc", &[("gone_v", "1 mm")], &[]);
    design(&dir, "refused.sc", &[("refused_v", "1 mm")], &[]);
    design(&dir, "c.sc", &[("c_v", "1 mm")], &[]);
    design(&dir, "b.sc", &[("b_v", "1 mm")], &[Link("c.sc", "C", false, &[], &[])]);
    design(&dir, "a.sc", &[("a_v", "1 mm")], &[Link("b.sc", "B", false, &[], &[])]);
    let mut s = design(
        &dir,
        "master.sc",
        &[("m_v", "1 mm")],
        &[Link("a.sc", "A", false, &[], &[]), Link("gone.sc", "Gone", false, &[], &[]), Link("refused.sc", "Refused", false, &[], &[])],
    );
    std::fs::remove_file(dir.join("gone.sc")).unwrap();
    // `c.sc` becomes a copy of `a.sc`, which links `b.sc`, which links it: a loop.
    std::fs::copy(dir.join("a.sc"), dir.join("c.sc")).unwrap();
    super::super::REFUSE.with(|r| *r.borrow_mut() = Some(("master.sc".into(), "refused.sc".into())));
    let reply = list(&mut s, json!({}));
    super::super::REFUSE.with(|r| *r.borrow_mut() = None);
    let state = |chain: &[&str]| {
        let at = place(&reply, chain);
        let found: Vec<_> = reply["rows"].as_array().unwrap().iter().filter(|r| r["defined_in"] == json!(at)).collect();
        (reply["placements"][at]["state"].clone(), found.len(), found.first().map(|r| r["name"].clone()))
    };
    assert_eq!(state(&["Gone"]), (json!("missing"), 1, Some(Value::Null)));
    assert_eq!(state(&["Refused"]), (json!("unreadable"), 1, Some(Value::Null)));
    assert_eq!(state(&["A", "B", "C", "B"]), (json!("loop"), 1, Some(Value::Null)));
    assert!(reply["placements"].as_array().unwrap().iter().all(|p| p["parent"] != json!(place(&reply, &["A", "B", "C", "B"]))));
    // A chain of links: 32 are listed, the 33rd is too deep. The links pass nothing.
    let deep = folder("deep");
    design(&deep, "f0.sc", &[("x_v", "1 mm")], &[]);
    design(&deep, "f1.sc", &[("x_v", "1 mm")], &[Link("f0.sc", "N", false, &[], &[])]);
    for i in 2..=34 {
        rewrite(&deep.join("f1.sc"), &deep.join(format!("f{i}.sc")), |doc| doc.links.values_mut().for_each(|l| l.path = format!("f{}.sc", i - 1)));
    }
    let mut top = Session::default();
    run(&mut top, "doc.open", json!({"path": deep.join("f34.sc")}));
    let reply = list(&mut top, json!({}));
    let chain = vec!["N"; 33];
    assert_eq!(reply["placements"][place(&reply, &chain[..32])]["state"], json!("changed_since_read"));
    assert_eq!(reply["placements"][place(&reply, &chain)]["state"], json!("too_deep"));
}

#[test]
fn a_design_that_would_fail_to_build_is_still_listed() {
    let dir = folder("fails");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    // Its box as high as nothing.
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| doc.params.iter_mut().for_each(|p| p.expr = "0 mm".into()));
    let reply = list(&mut s, json!({}));
    assert_eq!((&rows(&reply, "h")[0]["value"], &rows(&reply, "h")[0]["state"]), (&json!(0.0), &json!("changed_since_read")));
}

#[test]
fn hostile_files_are_cut_off_and_a_cancel_between_files_stops_the_listing() {
    let dir = folder("hostile");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    let param = |name: String, expr: String| solidcraft_doc::Param { name, expr, unit: "mm".into(), comment: String::new(), model: false };
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| {
        doc.params.push(param("n".repeat(1 << 20), "1 mm".into()));
        let long = "x".repeat(4096);
        doc.params
            .extend((0..10_000).map(|i| param(format!("p{i}_{long}"), if i == 0 { "1 mm".into() } else { format!("p{}_{long} + 1 mm", i - 1) })));
    });
    // A file is kept as what it expands to: this one, compressed, is a small part of that.
    let plain = std::fs::read(dir.join("part.sc")).unwrap();
    let packed = solidcraft_io::write_design_container(&solidcraft_io::read_design(&plain).unwrap()).unwrap();
    let expands = solidcraft_io::design_expanded_size(&packed);
    assert!(expands > 50 * packed.len() as u64 && expands > (plain.len() / 2) as u64, "{} {} {expands}", plain.len(), packed.len());
    let started = std::time::Instant::now();
    let reply = list(&mut s, json!({}));
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    assert_eq!(reply["truncated"], json!(true), "{}", reply["why"]);
    // Reading and decoding its 41 MB, then evaluating its parameters, take more than the budget before its rows reach the text limit.
    let why = reply["why"].as_str().unwrap();
    assert!(why.contains("more than one listing gives") || why.contains("more work to list"), "{why}");
    assert!(serde_json::to_vec(&reply).unwrap().len() < (40 << 20));
    // Cancel as the disk is asked for the first linked file: no other file is asked for after it, and nothing is listed.
    super::super::ASKED.with(|a| *a.borrow_mut() = (Some(1), Vec::new()));
    let progress = std::sync::Arc::new(solidcraft_doc::progress::Progress::default());
    let cancelled = solidcraft_doc::progress::watch(progress, || s.execute("parameters.all_designs", &json!({})));
    let asked = super::super::ASKED.with(|a| std::mem::take(&mut *a.borrow_mut()).1);
    assert!(matches!(cancelled, Err(crate::EngineError::Cancelled(_))), "{cancelled:?}");
    assert!(asked.iter().all(|f| *f == asked[0]), "{asked:?}");
}

/// A generated tree: each design file has `a`, `b` (lengths), `t` (an angle, or a length in some files) and its own `c<i>`; each links
/// files after it, some twice, by name or not, keeping some names, setting `b` from `a`; a leaf may be gone.
#[test]
fn generated_trees_list_each_value_where_the_drive_puts_it() {
    for seed in 1..=4u64 {
        let mut rng = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let mut next = |n: u64| {
            rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (rng >> 33) % n
        };
        let dir = folder(&format!("generated-{seed}"));
        let n = 3 + next(4) as usize;
        // Each file: its parameters, and its links (child, component, by name, keep `a`, set `b`).
        let mut files: Vec<(Vec<(String, String)>, Vec<(usize, String, bool, bool, bool)>)> = Vec::new();
        for i in 0..n {
            let t = if next(3) == 0 { "3 mm".to_owned() } else { format!("{} deg", 30 + i) };
            let params = vec![
                ("a".into(), format!("{} mm", 10 + i)),
                ("b".into(), format!("{} mm", 20 + i)),
                ("t".into(), t),
                (format!("c{i}"), format!("{i} mm")),
            ];
            let links = (0..next(3))
                .filter(|_| i + 1 < n)
                .map(|k| (i + 1 + next((n - i - 1) as u64) as usize, format!("L{k}"), next(3) > 0, next(4) == 0, next(3) == 0))
                .collect();
            files.push((params, links));
        }
        for i in (0..n).rev() {
            let (params, links) = &files[i];
            let params: Vec<(&str, &str)> = params.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
            let names: Vec<String> = links.iter().map(|l| format!("f{}.sc", l.0)).collect();
            let links: Vec<Link> = links
                .iter()
                .zip(&names)
                .map(|((_, name, by, keep, set), file)| {
                    Link(file, name, *by, if *keep { &["a"] } else { &[] }, if *set { &[("b", "a + 1 mm")] } else { &[] })
                })
                .collect();
            design(&dir, &format!("f{i}.sc"), &params, &links);
        }
        let gone = (next(2) == 0).then_some(n - 1);
        if let Some(g) = gone {
            std::fs::remove_file(dir.join(format!("f{g}.sc"))).unwrap();
        }
        let mut s = Session::default();
        run(&mut s, "doc.open", json!({"path": dir.join("f0.sc")}));
        let before = disk(&dir);
        let reply = list(&mut s, json!({}));
        assert_eq!(before, disk(&dir));
        // The test's own reading: each row by (its placement's chain, name) → (value, passed to, kept in, set by).
        type Row = (f64, BTreeSet<Vec<String>>, BTreeSet<Vec<String>>, Option<String>);
        let mut want: BTreeMap<(Vec<String>, String), Row> = BTreeMap::new();
        let mut problems = BTreeSet::new();
        // (file, chain, values, the row each name belongs to, the user names and kinds of the design above).
        let mut todo: Vec<(usize, Vec<String>, BTreeMap<String, f64>, BTreeMap<String, Vec<String>>)> = Vec::new();
        let own = |i: usize| -> BTreeMap<String, f64> {
            files[i].0.iter().map(|(k, v)| (k.clone(), v.split_whitespace().next().unwrap().parse::<f64>().unwrap())).collect()
        };
        let angle = |i: usize| files[i].0.iter().any(|(k, v)| k == "t" && v.ends_with("deg"));
        let root = own(0);
        for k in root.keys() {
            want.insert((vec![], k.clone()), (root[k], BTreeSet::new(), BTreeSet::new(), None));
        }
        todo.push((0, vec![], root, files[0].0.iter().map(|(k, _)| (k.clone(), vec![])).collect()));
        while let Some((i, chain, values, groups)) = todo.pop() {
            for (child, name, by, keep, set) in &files[i].1 {
                let mut at = chain.clone();
                at.push(name.clone());
                if gone == Some(*child) {
                    problems.insert(at);
                    continue;
                }
                let mut mine = own(*child);
                let mut mine_groups = BTreeMap::new();
                for (k, v) in mine.clone() {
                    let kinds = k != "t" || angle(i) == angle(*child);
                    let taken = *by && values.contains_key(&k) && !(*keep && k == "a") && !(*set && k == "b");
                    if taken && kinds {
                        mine.insert(k.clone(), values[&k]);
                        let row = want.get_mut(&(groups[&k].clone(), k.clone())).unwrap();
                        row.1.insert(at.clone());
                        mine_groups.insert(k.clone(), groups[&k].clone());
                        continue;
                    }
                    let value = if *set && k == "b" { values["a"] + 1.0 } else { v };
                    mine.insert(k.clone(), value);
                    if *by && values.contains_key(&k) && !(*set && k == "b") {
                        want.get_mut(&(groups[&k].clone(), k.clone())).unwrap().2.insert(at.clone());
                    }
                    want.insert(
                        (at.clone(), k.clone()),
                        (value, BTreeSet::new(), BTreeSet::new(), (*set && k == "b").then(|| "a + 1 mm".to_owned())),
                    );
                    mine_groups.insert(k.clone(), at.clone());
                }
                todo.push((*child, at, mine, mine_groups));
            }
        }
        // The reply, read the same way.
        let places = reply["placements"].as_array().unwrap();
        let chain_of = |mut at: usize| {
            let mut chain = Vec::new();
            while let Some(parent) = places[at]["parent"].as_u64() {
                chain.push(places[at]["name"].as_str().unwrap().to_owned());
                at = parent as usize;
            }
            chain.reverse();
            chain
        };
        let chains = |list: &Value, key: Option<&str>| {
            list.as_array().unwrap().iter().map(|p| chain_of(key.map_or(p, |k| &p[k]).as_u64().unwrap() as usize)).collect::<BTreeSet<_>>()
        };
        let mut got = BTreeMap::new();
        let mut got_problems = BTreeSet::new();
        for r in reply["rows"].as_array().unwrap() {
            let at = chain_of(r["defined_in"].as_u64().unwrap() as usize);
            match r["name"].as_str() {
                None => {
                    assert_eq!(r["state"], json!("missing"), "{r}");
                    got_problems.insert(at);
                }
                Some(name) => {
                    let set_by = r["set_by"]["expression"].as_str().map(str::to_owned);
                    got.insert(
                        (at, name.to_owned()),
                        (r["value"].as_f64().unwrap(), chains(&r["passed_to"], None), chains(&r["kept_own_in"], Some("placement")), set_by),
                    );
                }
            }
        }
        assert_eq!(got, want, "seed {seed}: {reply}");
        assert_eq!(got_problems, problems, "seed {seed}");
        assert_eq!(reply["truncated"], json!(false));
    }
}

/// A hostile tree's listing: within 60 s, cut off, saying why, and a reply under 40 MiB.
fn cut_off_in_time(s: &mut Session) -> Value {
    let started = std::time::Instant::now();
    let reply = list(s, json!({}));
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    assert_eq!(reply["truncated"], json!(true), "{}", reply["why"]);
    assert!(reply["why"].as_str().is_some_and(|w| !w.is_empty()), "{}", reply["why"]);
    assert!(serde_json::to_vec(&reply).unwrap().len() < (40 << 20));
    reply
}

#[test]
fn a_design_with_two_thousand_matched_drive_rules_is_cut_off() {
    use solidcraft_doc::config::{Column, ConfigRule, RuleCondition, RuleEffect};
    let dir = folder("rules");
    design(&dir, "part.sc", &[("h", "10 mm"), ("w", "1 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[("h", "12 mm")], &[Link("part.sc", "P", true, &[], &[])]);
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| {
        // Each rule that drives `w` copies the design: a large one.
        doc.params.extend((0..2_000).map(|i| solidcraft_doc::Param {
            name: format!("pad{i}"),
            expr: format!("1 mm{}", " + 0 mm".repeat(400)),
            unit: "mm".into(),
            comment: String::new(),
            model: false,
        }));
        doc.configs.columns.push(Column::Param("w".into()));
        doc.configs.rules = (0..solidcraft_doc::config::MAX_RULES)
            .map(|i| ConfigRule {
                id: format!("r{i}"),
                name: format!("r{i}"),
                enabled: true,
                length_unit: None,
                enforce_on_edit: false,
                condition: RuleCondition::Always,
                effect: RuleEffect::DriveParameter { parameter: "w".into(), expression: format!("h + {i} mm") },
            })
            .collect();
    });
    cut_off_in_time(&mut s);
}

#[test]
fn a_measured_value_kept_differs_from_the_models_at_full_precision_not_as_shown() {
    let dir = folder("exact");
    design(&dir, "part.sc", &[("big", "1 mm")], &[]);
    let mut s = Session::default();
    run(&mut s, "sketch.create", json!({"plane": "XY", "name": "Gauge"}));
    run(&mut s, "sketch.line", json!({"points": [[0, 0], [5, 0]]}));
    run(&mut s, "sketch.dimension", json!({"entities": ["l1"], "driven": true, "name": "gauge"}));
    run(&mut s, "sketch.finish", json!({}));
    run(&mut s, "parameters.add", json!({"name": "big", "expression": "gauge * 1000000"}));
    run(&mut s, "file.save", json!({"path": dir.join("master.sc")}));
    run(&mut s, "component.insert_design", json!({"path": dir.join("part.sc"), "name": "P"}));
    run(&mut s, "component.link_parameters", json!({"component": "P", "by_name": true}));
    assert_eq!(rows(&list(&mut s, json!({})), "big")[0]["state"], json!("current"));
    // The value the design keeps for `gauge`, as against what its model measures (5 mm).
    let mut keep = |v: f64| {
        let doc = std::sync::Arc::make_mut(&mut s.doc);
        for f in &mut doc.features {
            if let solidcraft_doc::FeatureKind::Sketch { sketch, .. } = &mut f.kind {
                sketch.constraints.iter_mut().filter(|c| c.driven_param.as_deref() == Some("gauge")).for_each(|c| c.kind.set_value(v));
            }
        }
        list(&mut s, json!({}))
    };
    // Below what is shown (`big` shows the same to six places), but a millionth of a millimetre, multiplied, is a millimetre.
    let reply = keep(5.000_000_1);
    // One row: the part takes it by name.
    assert_eq!((rows(&reply, "big").len(), &rows(&reply, "big")[0]["state"]), (1, &json!("not_worked_out")), "{reply}");
    // Float noise, inside the tolerance rules compare with, is the same value.
    let reply = keep(5.0 + 1e-12);
    assert_eq!(rows(&reply, "big")[0]["state"], json!("current"), "{reply}");
}

#[test]
fn ten_thousand_expressions_on_ten_thousand_parameters_are_cut_off_with_no_search_per_name() {
    let dir = folder("expressions");
    design(&dir, "part.sc", &[("h", "1 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[("base", "1 mm")], &[Link("part.sc", "P", false, &[], &[("h", "base")])]);
    let param = |name: String| solidcraft_doc::Param { name, expr: "1 mm".into(), unit: "mm".into(), comment: String::new(), model: false };
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| doc.params.extend((0..10_000).map(|i| param(format!("p{i}")))));
    let doc = std::sync::Arc::make_mut(&mut s.doc);
    for link in doc.links.values_mut() {
        link.parameter_expressions.extend((0..10_000).map(|i| (format!("p{i}"), format!("base + {i} mm"))));
    }
    super::super::super::parameters::SEARCHES.with(|n| n.set(0));
    cut_off_in_time(&mut s);
    assert_eq!(super::super::super::parameters::SEARCHES.with(std::cell::Cell::get), 0, "each name is found in one map");
}

#[test]
fn a_hundred_thousand_links_with_long_names_are_cut_off() {
    let dir = folder("links");
    let mut s = design(&dir, "master.sc", &[("base", "1 mm")], &[]);
    let long = format!("{}/x.sc", ["n"; 2000].join("/"));
    let doc = std::sync::Arc::make_mut(&mut s.doc);
    doc.links.extend((0..100_000u64).map(|i| (1_000_000 + i, solidcraft_doc::DesignLink { path: format!("{i}/{long}"), ..Default::default() })));
    let reply = cut_off_in_time(&mut s);
    assert!(reply["placements"].as_array().unwrap().len() < 100_000);
}

#[test]
fn a_link_named_by_seven_mebibytes_of_control_characters_is_cut_off_before_its_reply_holds_them() {
    let dir = folder("escaped");
    let mut s = design(&dir, "master.sc", &[("base", "1 mm")], &[]);
    let path = format!("{}.sc", "\u{1}".repeat(7 << 20));
    std::sync::Arc::make_mut(&mut s.doc).links.insert(1_000_000, solidcraft_doc::DesignLink { path, ..Default::default() });
    let reply = cut_off_in_time(&mut s);
    assert_eq!(reply["files"].as_array().map(Vec::len), Some(1), "only this design's file");
}

#[test]
fn a_sketch_of_a_hundred_thousand_constraints_and_text_expressions_is_cut_off() {
    let dir = folder("sketch");
    let mut part = Session::default();
    run(&mut part, "sketch.create", json!({"plane": "XY", "name": "Big"}));
    run(&mut part, "sketch.line", json!({"points": [[0, 0], [5, 0]]}));
    run(&mut part, "sketch.dimension", json!({"entities": ["l1"], "value": 5, "name": "w"}));
    run(&mut part, "sketch.finish", json!({}));
    run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": 10, "body_name": "Box"}));
    run(&mut part, "file.save", json!({"path": dir.join("part.sc")}));
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| {
        for f in &mut doc.features {
            if let solidcraft_doc::FeatureKind::Sketch { sketch, .. } = &mut f.kind {
                let c = sketch.constraints[0].clone();
                sketch.constraints.extend(std::iter::repeat_n(c, 100_000));
                let mut point = sketch.points[0].clone();
                point.exprs =
                    Some(Box::new(solidcraft_sketch::PointExprs { x: Some(format!("1 mm{}", " + 1 mm".repeat(64))), y: Some("2 mm".into()) }));
                sketch.points.extend(std::iter::repeat_n(point, 100_000));
            }
        }
    });
    let mut s = design(&dir, "master.sc", &[("w", "7 mm")], &[Link("part.sc", "P", true, &[], &[])]);
    for _ in 0..3 {
        run(&mut s, "component.insert_design", json!({"path": dir.join("part.sc")}));
    }
    cut_off_in_time(&mut s);
}

#[test]
fn each_design_is_indexed_once_whatever_its_rows_and_placements() {
    let dir = folder("indexed");
    let params: Vec<(String, String)> =
        (0..200).map(|i| (format!("q{i}"), if i == 0 { "1 mm".into() } else { format!("q{} + 1 mm", i - 1) })).collect();
    let params: Vec<(&str, &str)> = params.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    design(&dir, "part.sc", &params, &[]);
    let links: Vec<Link> = ["A", "B", "C", "D", "E"].iter().map(|n| Link("part.sc", n, true, &[], &[])).collect();
    let mut s = design(&dir, "master.sc", &params, &links);
    super::super::INDEXES.with(|n| n.set(0));
    super::super::super::parameters::SEARCHES.with(|n| n.set(0));
    let reply = list(&mut s, json!({}));
    assert_eq!(reply["truncated"], json!(false), "{}", reply["why"]);
    // This design and its one file, whatever the 200 rows and 5 placements: one index each, and no search of a design's list per name.
    assert_eq!(super::super::INDEXES.with(std::cell::Cell::get), 2);
    assert_eq!(super::super::super::parameters::SEARCHES.with(std::cell::Cell::get), 0);
    assert_eq!(rows(&reply, "q0")[0]["used_by"].as_array().unwrap().len(), 2, "{}", rows(&reply, "q0")[0]);
}

#[test]
fn a_thousand_refusals_of_one_file_keep_one_text_and_a_count() {
    let dir = folder("refusals");
    design(&dir, "refused.sc", &[("v", "1 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[], &[Link("refused.sc", "R", false, &[], &[])]);
    let doc = std::sync::Arc::make_mut(&mut s.doc);
    let link = doc.links.values().next().unwrap().clone();
    doc.links.extend((0..999u64).map(|i| (1_000_000 + i, link.clone())));
    super::super::REFUSE.with(|r| *r.borrow_mut() = Some(("master.sc".into(), "refused.sc".into())));
    let (open, by_file) = (BTreeSet::new(), BTreeMap::new());
    let given = super::super::Given { open: &open, tabs: &[], by_file: &by_file, listing: true };
    let mut ledger = super::Ledger::new();
    let (_, facts, edges, _) = super::super::read_all(&s.doc, s.path.as_deref(), &given, None, Some(&mut ledger));
    super::super::REFUSE.with(|r| *r.borrow_mut() = None);
    let refused: Vec<_> = edges.iter().filter_map(|e| e.refused.clone()).collect();
    assert_eq!(refused.len(), 1000);
    assert!(refused.iter().all(|r| std::sync::Arc::ptr_eq(r, &refused[0])), "one text for the file");
    assert_eq!(facts.iter().map(|f| f.refusals).max(), Some(1000));
}

/// The steps a listing takes, before its walk and in all, for 10 placements of the largest design in the repository, with and without a
/// configuration, and for a generated tree: the budget's measure (`--nocapture` prints them).
#[test]
fn ten_placements_of_a_large_design_list_in_full() {
    let dir = folder("large");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/render/selene/models/SELENE-functional.solidcraft");
    std::fs::copy(&source, dir.join("large.solidcraft")).unwrap();
    // Linked through a small part, then to it: a listing reads it and never builds it.
    design(&dir, "part.sc", &[("h", "1 mm")], &[]);
    let names: Vec<String> = (0..10).map(|i| format!("L{i}")).collect();
    let links: Vec<Link> = names.iter().map(|n| Link("part.sc", n, true, &[], &[])).collect();
    design(&dir, "master.sc", &[("base", "1 mm")], &links);
    rewrite(&dir.join("master.sc"), &dir.join("master.sc"), |doc| doc.links.values_mut().for_each(|l| l.path = "large.solidcraft".into()));
    let mut s = Session::default();
    run(&mut s, "doc.open", json!({"path": dir.join("master.sc")}));
    let reply = list(&mut s, json!({}));
    let spent = super::super::SPENT.with(std::cell::Cell::get);
    println!("10 placements of SELENE: discovery {}, walk and used_by {}, of {}", spent.0, spent.1 - spent.0, super::BUDGET);
    assert_eq!(reply["truncated"], json!(false), "{}", reply["why"]);
    // Each placement in a configuration of its design.
    let mut large = Session::default();
    run(&mut large, "doc.open", json!({"path": dir.join("large.solidcraft")}));
    let cells = vec![String::new(); large.doc.configs.columns.len()];
    let row = std::sync::Arc::make_mut(&mut large.doc).add_configuration_row("Only".into(), cells).unwrap();
    let identity = large.doc.configs.row_identity(row);
    run(&mut large, "file.save", json!({"path": dir.join("large.solidcraft")}));
    for link in std::sync::Arc::make_mut(&mut s.doc).links.values_mut() {
        (link.configuration, link.configuration_identity) = (Some(row), identity);
    }
    let reply = list(&mut s, json!({}));
    let spent = super::super::SPENT.with(std::cell::Cell::get);
    let listed = reply["placements"].as_array().unwrap().iter().filter(|p| p["state"] != json!("truncated")).count();
    println!(
        "10 placements of SELENE, configured: discovery {}, walk and used_by {}, {listed} of 11 placements, why {}",
        spent.0,
        spent.1 - spent.0,
        reply["why"]
    );
    // 500 placements of a design of a megabyte, as they are.
    let text = |i| solidcraft_doc::text_params::TextParam { name: format!("t{i}"), text: "x".repeat(4000), comment: String::new(), built: false };
    design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| doc.text_params = (0..250).map(text).collect());
    let reply = list(&mut placed(&dir, 500), json!({}));
    let spent = super::super::SPENT.with(std::cell::Cell::get);
    println!("500 placements of a megabyte: discovery {}, walk and used_by {}, why {}", spent.0, spent.1 - spent.0, reply["why"]);
    assert_eq!(reply["truncated"], json!(false), "{}", reply["why"]);
}

#[test]
fn a_text_unit_padded_by_a_mebibyte_is_read_once_and_charged_at_each_placement() {
    let dir = folder("text-unit");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    design(&dir, "master.sc", &[], &[Link("part.sc", "P", false, &[], &[])]);
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| doc.params.iter_mut().for_each(|p| p.unit = format!("text{}", " ".repeat(1 << 20))));
    let reply = cut_off_in_time(&mut placed(&dir, 9_000));
    assert!(reply["placements"].as_array().unwrap().len() < 1000, "{}", reply["why"]);
    // Below a parent its link drives, a number's unit as long, found by name for each of 5,000 parameters of its name.
    design(&dir, "mid.sc", &[("mid_v", "1 mm"), ("h", "1 mm")], &[Link("part.sc", "P", true, &[], &[])]);
    design(&dir, "master.sc", &[], &[Link("mid.sc", "M", false, &[], &[("mid_v", "2 mm")])]);
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| {
        let first = solidcraft_doc::Param { unit: format!("mm{}", " ".repeat(1 << 20)), ..doc.params[0].clone() };
        doc.params =
            std::iter::once(first).chain(std::iter::repeat_n(solidcraft_doc::Param { unit: "mm".into(), ..doc.params[0].clone() }, 5000)).collect();
    });
    let reply = cut_off_in_time(&mut placed(&dir, 9_000));
    assert!(reply["placements"].as_array().unwrap().len() < 1000, "{}", reply["why"]);
    // Placed by name, a model parameter of the name first, and after it the user one with the long unit.
    design(&dir, "master.sc", &[("h", "1 mm")], &[Link("part.sc", "P", true, &[], &[])]);
    rewrite(&dir.join("part.sc"), &dir.join("part.sc"), |doc| {
        doc.params = vec![solidcraft_doc::Param { unit: "mm".into(), model: true, ..doc.params[0].clone() }, doc.params[0].clone()];
    });
    let reply = cut_off_in_time(&mut placed(&dir, 9_000));
    assert!(reply["placements"].as_array().unwrap().len() < 1000, "{}", reply["why"]);
}

#[cfg(unix)]
#[test]
fn a_short_name_through_a_long_folder_is_charged_by_what_it_resolves_to() {
    let dir = folder("long-folder");
    let long = (0..15).fold(dir.clone(), |d, i| d.join(format!("{i}{}", "d".repeat(200))));
    std::fs::create_dir_all(&long).unwrap();
    std::os::unix::fs::symlink(&long, dir.join("a")).unwrap();
    design(&long, "part.sc", &[("h", "10 mm")], &[]);
    design(&dir, "master.sc", &[], &[Link("a/part.sc", "P", false, &[], &[])]);
    let mut s = placed(&dir, 2_000);
    std::sync::Arc::make_mut(&mut s.doc).links.values_mut().for_each(|l| l.path = "a/part.sc".into());
    list(&mut s, json!({}));
    assert!(super::super::SPENT.with(std::cell::Cell::get).0 > 2_000 * 8 * 3_000);
}

#[cfg(unix)]
#[test]
fn a_file_there_that_cannot_be_read_uses_up_the_listing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = folder("unreadable-file");
    design(&dir, "part.sc", &[("h", "10 mm")], &[]);
    design(&dir, "other.sc", &[("o_v", "1 mm")], &[]);
    let mut s = design(&dir, "master.sc", &[("base", "1 mm")], &[Link("part.sc", "P", false, &[], &[]), Link("other.sc", "O", false, &[], &[])]);
    // A directory in place of a file is refused as before, and the listing goes on.
    std::fs::remove_file(dir.join("other.sc")).unwrap();
    std::fs::create_dir(dir.join("other.sc")).unwrap();
    let reply = list(&mut s, json!({}));
    assert_eq!((&reply["truncated"], &reply["placements"][place(&reply, &["O"])]["state"]), (&json!(false), &json!("unreadable")));
    std::fs::set_permissions(dir.join("part.sc"), std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(dir.join("part.sc")).is_err() {
        assert_eq!(list(&mut s, json!({}))["why"], json!(super::WORK));
    }
}

#[test]
fn the_index_of_long_model_expressions_counts_what_it_keeps() {
    let dir = folder("kept-index");
    let mut s = design(&dir, "master.sc", &[("base", "1 mm")], &[]);
    let model = |i: usize| solidcraft_doc::Param {
        name: format!("m{i}"),
        expr: format!("{}{i}", "x".repeat(4000)),
        unit: "mm".into(),
        comment: String::new(),
        model: true,
    };
    std::sync::Arc::make_mut(&mut s.doc).params.extend((0..5000).map(model));
    assert_eq!(cut_off_in_time(&mut s)["why"], json!(super::MORE));
}

#[test]
fn every_place_of_a_captured_joint_is_charged() {
    let dir = folder("captured");
    let mut s = design(&dir, "master.sc", &[("base", "1 mm")], &[]);
    let doc = std::sync::Arc::make_mut(&mut s.doc);
    let joint = solidcraft_doc::CapturedJoint { joint: 1, values: Vec::new(), exprs: vec![None; 64] };
    let kind = solidcraft_doc::FeatureKind::CapturePosition { moves: Vec::new(), joints: vec![joint; 100_000] };
    let first = doc.features[0].clone();
    doc.features.push(solidcraft_doc::Feature { id: 1 << 40, kind, ..first });
    list(&mut s, json!({}));
    let spent = super::super::SPENT.with(std::cell::Cell::get);
    assert!(spent.1 - spent.0 > 6_400_000, "{spent:?}");
}

#[test]
fn a_solve_is_charged_by_its_sketchs_whole_saved_text() {
    let mut sketch = solidcraft_sketch::Sketch::default();
    sketch.wires.push(serde_json::from_value(json!({"id": "w", "pts": vec![[0.0, 0.0, 0.0]; 1000]})).unwrap());
    let long = "t".repeat(5000);
    let equation = json!({"curve": "c", "y": long, "start": "0", "end": "1", "tolerance": 0.1, "variable_unit": "number"});
    sketch.equations.push(serde_json::from_value(equation).unwrap());
    sketch.groups.push(serde_json::from_value(json!({"id": "g", "curves": vec!["c"; 5000], "axis": "a", "length": 1.0, "points": []})).unwrap());
    assert!(super::sketch_size(&sketch) > 26_000);
}

#[test]
fn a_root_path_of_control_characters_and_a_filter_of_forty_mebibytes_are_kept_within_the_reply() {
    let dir = folder("root-path");
    let mut s = design(&dir, "master.sc", &[("base", "1 mm")], &[]);
    s.path = Some(dir.join(format!("{}.sc", "\u{1}".repeat(7 << 20))).display().to_string());
    cut_off_in_time(&mut s);
    // Plain, and short enough for the reply once, not for each copy the listing holds.
    s.path = Some(dir.join(format!("{}.sc", "a".repeat(12 << 20))).display().to_string());
    assert_eq!(cut_off_in_time(&mut s)["why"], json!(super::MORE));
    s.path = Some(dir.join("master.sc").display().to_string());
    let reply = list(&mut s, json!({"filter": "b".repeat(40 << 20)}));
    assert!(reply["truncated"] == json!(true) && serde_json::to_vec(&reply).unwrap().len() < (40 << 20));
}
