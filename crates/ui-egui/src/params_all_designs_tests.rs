use std::cell::Cell;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};

use serde_json::json;
use solidcraft_engine::Session;

use super::super::redesign::View;
use super::*;
use crate::scenario::Harness;

thread_local! {
    /// The next read waits for this before it starts; with its sender gone it ends without a word.
    pub(super) static GATE: Cell<Option<Receiver<()>>> = const { Cell::new(None) };
    /// The page runs as in the browser build.
    pub(super) static BROWSER: Cell<bool> = const { Cell::new(false) };
}

fn held() -> Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    GATE.set(Some(rx));
    tx
}

/// A design of `params` with a box as long as `box_w`, placing `child` (linked by name) when given, saved at `path`.
fn save(path: &Path, params: &[(&str, &str)], child: Option<(&Path, &str)>) {
    let mut s = Session::default();
    for (name, expression) in params {
        s.execute("parameters.add", &json!({"name": name, "expression": expression})).unwrap();
    }
    s.execute("solid.box", &json!({"length": "box_w", "width": 20, "height": 10})).unwrap();
    if let Some((file, name)) = child {
        s.execute("component.insert_design", &json!({"path": file, "name": name})).unwrap();
        s.execute("component.link_parameters", &json!({"component": name, "by_name": true})).unwrap();
    }
    s.execute("file.save", &json!({"path": path})).unwrap();
}

/// The range box's three levels: range_box passes `box_w` by name to main_box, which passes it by name to door; `door_travel` is
/// door's own. The window shows range_box with the Parameters window on All Designs, read.
fn range_box() -> Harness {
    let mut h = Harness::new();
    let (door, main) = (h.dir.join("door.sc"), h.dir.join("main_box.sc"));
    save(&door, &[("box_w", "600 mm"), ("door_travel", "90 mm")], None);
    save(&main, &[("box_w", "600 mm")], Some((&door, "door")));
    h.app.run("parameters.add", json!({"name": "box_w", "expression": "700 mm"})).unwrap();
    h.app.run("component.insert_design", json!({"path": main, "name": "main_box"})).unwrap();
    h.app.run("component.link_parameters", json!({"component": "main_box", "by_name": true})).unwrap();
    h.app.run("file.save", json!({"path": h.dir.join("range_box.sc")})).unwrap();
    crate::params_dialog::open(&mut h.app);
    h.frames(2);
    h.step(&json!({"click": {"handle": "params:view:all_designs"}})).unwrap();
    settle(&mut h);
    h
}

fn d(h: &Harness) -> &ParamsDialog {
    h.app.params.as_ref().expect("the window is open")
}

/// Frames until no read runs and no change is still to land.
fn settle(h: &mut Harness) {
    let began = std::time::Instant::now();
    h.frames(2);
    while h.app.params.as_ref().is_some_and(|d| d.all.job.is_some()) || h.app.change_waits() {
        assert!(began.elapsed() < std::time::Duration::from_secs(120), "the read went on");
        std::thread::sleep(std::time::Duration::from_millis(1));
        h.frame();
    }
    h.frames(3);
}

fn listing(h: &Harness) -> Arc<Listing> {
    d(h).all.reply.as_ref().expect("a reply").1.clone()
}

/// The rows of `name`: the chain of each one's placement, and the chains it is passed to.
fn rows_of(h: &Harness, name: &str) -> Vec<(String, Vec<String>)> {
    let l = listing(h);
    let chain = |p: &usize| l.chain(*p);
    l.reply.rows.iter().filter(|r| r.name.as_deref() == Some(name)).map(|r| (chain(&r.defined_in), r.passed_to.iter().map(chain).collect())).collect()
}

fn index_of(h: &Harness, name: &str, chain: &str) -> usize {
    let l = listing(h);
    l.reply.rows.iter().position(|r| r.name.as_deref() == Some(name) && l.chain(r.defined_in) == chain).expect("the row")
}

/// Pick `item` in the "…" menu of row `i`.
fn pick(h: &mut Harness, i: usize, item: &str) {
    h.step(&json!({"click": {"handle": std::format!("params:all:menu:{i}")}})).unwrap();
    h.frames(2);
    h.step(&json!({"widget": item})).unwrap();
    settle(h);
}

fn kept(h: &Harness, component: &str) -> Vec<String> {
    let doc = &h.app.session.doc;
    let id = doc.components.iter().find(|c| c.name == component).unwrap().id;
    doc.links[&id].parameters_kept.iter().cloned().collect()
}

#[test]
fn the_range_box_lists_each_value_once_where_it_is_defined_and_the_filters_read_nothing() {
    let mut h = range_box();
    assert_eq!(rows_of(&h, "box_w"), [("range_box".into(), vec!["range_box / main_box".into(), "range_box / main_box / door".into()])]);
    assert_eq!(rows_of(&h, "door_travel"), [("range_box / main_box / door".into(), vec![])]);
    assert_eq!(h.widgets("range_box / main_box, range_box / main_box / door").len(), 1, "passed to, in the table");
    let reads = d(&h).all.reads;
    h.app.params.as_mut().unwrap().filter = "door".into();
    h.frames(3);
    assert_eq!(crate::scenario::count_of("params:all:count"), Some(1.0));
    h.app.params.as_mut().unwrap().filter.clear();
    h.step(&json!({"click": {"handle": "params:all:passed_only"}})).unwrap();
    h.frames(3);
    assert_eq!(crate::scenario::count_of("params:all:count"), Some(1.0), "box_w alone is passed");
    assert_eq!(d(&h).all.reads, reads, "the filters read nothing");
}

#[test]
fn a_value_of_this_design_is_edited_as_on_the_named_page_and_the_others_say_where_to_change_them() {
    let mut h = range_box();
    let reads = d(&h).all.reads;
    h.run(&json!([{"click": {"handle": "params:all:expr:box_w"}}, {"key": "A", "cmd": true}, {"text": "650 mm"}, {"key": "Enter"}])).unwrap();
    settle(&mut h);
    assert_eq!(h.app.session.doc.param("box_w").unwrap().expr, "650 mm");
    assert_eq!(d(&h).all.reads, reads + 1, "read again for the new state");
    assert!(fresh(&h.app, d(&h)));
    h.app.run("edit.undo", json!({})).unwrap();
    assert_eq!(h.app.session.doc.param("box_w").unwrap().expr, "700 mm", "one undo step");
    settle(&mut h);
    let (l, door) = (listing(&h), index_of(&h, "door_travel", "range_box / main_box / door"));
    assert!(own(&l, door).is_none(), "a value of door is not edited here");
    assert_eq!(where_to_change(&l, &l.reply.rows[door]), tr!("parameters.all.defined_elsewhere", file = "door.sc"));
    assert!(h.app.session.doc.param("door_travel").is_none());
}

#[test]
fn keep_its_own_and_take_from_master_change_the_links_kept_list_alone_each_in_one_undo_step() {
    let mut h = range_box();
    let master = index_of(&h, "box_w", "range_box");
    pick(&mut h, master, "Keep Its Own in main_box");
    assert_eq!(kept(&h, "main_box"), ["box_w"]);
    assert_eq!(rows_of(&h, "box_w")[1], ("range_box / main_box".into(), vec!["range_box / main_box / door".into()]), "main_box's own row");
    let own = index_of(&h, "box_w", "range_box / main_box");
    pick(&mut h, own, "Take from Master in main_box");
    assert!(kept(&h, "main_box").is_empty());
    h.app.run("edit.undo", json!({})).unwrap();
    assert_eq!(kept(&h, "main_box"), ["box_w"]);
    h.app.run("edit.undo", json!({})).unwrap();
    assert!(kept(&h, "main_box").is_empty());
    let id = h.app.session.doc.components.iter().find(|c| c.name == "main_box").unwrap().id;
    assert!(h.app.session.doc.links[&id].parameters_by_name && h.app.session.doc.links[&id].parameter_expressions.is_empty());
}

#[test]
fn open_design_opens_the_file_and_show_in_browser_selects_the_top_level_component() {
    let mut h = range_box();
    let door = index_of(&h, "door_travel", "range_box / main_box / door");
    pick(&mut h, door, "Show main_box in Browser");
    let id = h.app.session.doc.components.iter().find(|c| c.name == "main_box").unwrap().id;
    let path = h.app.session.doc.first_path(id);
    assert!(h.app.session.selection.iter().any(|s| matches!(s, solidcraft_engine::Sel::Occurrence { path: p } if *p == path)));
    pick(&mut h, door, "Open door.sc");
    let began = std::time::Instant::now();
    while !h.app.session.path.as_deref().is_some_and(|p| p.ends_with("door.sc")) {
        assert!(began.elapsed() < std::time::Duration::from_secs(60), "door.sc opens in a tab");
        h.frame();
    }
}

#[test]
fn a_missing_file_a_loop_and_a_cut_off_reply_each_say_why() {
    let mut h = range_box();
    std::fs::remove_file(h.dir.join("door.sc")).unwrap();
    h.step(&json!({"click": {"handle": "params:all:read_again"}})).unwrap();
    settle(&mut h);
    let l = listing(&h);
    let missing = l.reply.rows.iter().position(|r| r.name.is_none()).expect("a row for the missing file");
    assert_eq!(
        (l.reply.rows[missing].state.as_str(), l.chain(l.reply.rows[missing].defined_in).as_str()),
        ("missing", "range_box / main_box / door")
    );
    assert_eq!(h.widgets(&l.cell(&l.reply.rows[missing], STATE)).len(), 1, "its state and why, in the table");
    let reply: Reply = serde_json::from_value(json!({
        "files": [null], "truncated": true, "why": "past the listing's limit of placements",
        "placements": [{"parent": null, "file": 0}, {"parent": 0, "component": 1, "name": "a"}],
        "rows": [{"name": null, "state": "loop", "why": "it links back to a design above it", "defined_in": 1}],
    }))
    .unwrap();
    let key = key(&h.app);
    h.app.params.as_mut().unwrap().all.reply = Some((key, Arc::new(Listing::of(reply))));
    h.frames(3);
    assert_eq!(h.widgets("past the listing's limit of placements").len(), 1);
    assert_eq!(h.widgets(&std::format!("{}: it links back to a design above it", tr!("parameters.all.loop"))).len(), 1);
}

#[test]
fn leaving_the_page_closing_the_window_or_another_design_stops_the_read() {
    let mut h = range_box();
    for leave in 0..3 {
        let _gate = held();
        h.step(&json!({"click": {"handle": "params:all:read_again"}})).unwrap();
        h.frames(2);
        let progress = d(&h).all.job.as_ref().expect("a read").progress.clone();
        match leave {
            0 => h.step(&json!({"click": {"handle": "params:view:named"}})).unwrap(),
            1 => crate::params_dialog::close(&mut h.app),
            _ => h.app.run("file.new", json!({})).map(drop).unwrap(),
        }
        h.frames(3);
        assert!(progress.is_cancelled(), "case {leave}");
        if leave < 2 {
            crate::params_dialog::open(&mut h.app);
            h.frames(2);
            h.step(&json!({"click": {"handle": "params:view:all_designs"}})).unwrap();
            settle(&mut h);
        }
    }
}

#[test]
fn a_reply_read_before_the_design_changed_is_never_shown_as_current() {
    let mut h = range_box();
    let gate = held();
    h.step(&json!({"click": {"handle": "params:all:read_again"}})).unwrap();
    h.frames(2);
    let first = d(&h).all.job.as_ref().expect("a read").progress.clone();
    let before = h.app.session.model_revision();
    h.app.run("parameters.change", json!({"name": "box_w", "expression": "710 mm"})).unwrap();
    let began = std::time::Instant::now();
    while !first.is_cancelled() {
        assert!(!fresh(&h.app, d(&h)), "nothing shows as current while the read for the state before runs");
        assert!(began.elapsed() < std::time::Duration::from_secs(60), "the read for revision {before} stops at {}", h.app.session.model_revision());
        h.frame();
    }
    assert!(!fresh(&h.app, d(&h)));
    drop(gate);
    settle(&mut h);
    assert!(fresh(&h.app, d(&h)));
    let l = listing(&h);
    assert_eq!(l.reply.rows.iter().find(|r| r.name.as_deref() == Some("box_w")).unwrap().expression, "710 mm");
}

#[test]
fn a_remembered_page_opens_and_the_browser_build_reads_nothing() {
    let mut h = Harness::new();
    for (remembered, view) in [(json!(true), View::Dimensions), (json!(false), View::Named), (json!("all_designs"), View::AllDesigns)] {
        h.ctx.data_mut(|m| match &remembered {
            Value::Bool(b) => {
                m.remove::<String>(egui::Id::unique("sc_parameters_view"));
                m.insert_persisted(egui::Id::unique("sc_parameters_view"), *b);
            }
            _ => m.insert_persisted(egui::Id::unique("sc_parameters_view"), "all_designs".to_owned()),
        });
        BROWSER.set(true);
        crate::params_dialog::open(&mut h.app);
        h.frames(3);
        assert!(d(&h).redesign.view == view);
        h.app.params = None;
        h.frames(1);
    }
    crate::params_dialog::open(&mut h.app);
    h.frames(3);
    assert_eq!((d(&h).all.reads, h.widgets(tr!("parameters.all.desktop_only")).len()), (0, 1));
    BROWSER.set(false);
}

#[test]
fn a_long_placement_name_stays_short_and_links_of_one_name_are_told_apart() {
    let long = "w".repeat(1 << 20);
    let x = "x".repeat(70);
    let mut placements = vec![
        json!({"parent": null, "file": 0}),
        json!({"parent": 0, "component": 5, "name": "door"}),
        json!({"parent": 0, "component": 6, "name": "door"}),
        json!({"parent": 1, "component": 1, "name": long}),
        json!({"parent": 0, "component": 7, "name": "door (5)"}),
        json!({"parent": 0, "component": 8, "name": std::format!("{x}a")}),
        json!({"parent": 0, "component": 9, "name": std::format!("{x}b")}),
        json!({"parent": 0, "component": 10, "name": "top"}),
    ];
    // Names made to read like another's with its component, as a suffix once did.
    placements.extend((1..=8).map(|n| json!({"parent": 0, "component": 20 + n, "name": std::format!("door{}", " (5)".repeat(n))})));
    // A problem row 33 levels below its top-level link.
    let start = placements.len();
    placements.extend((0..33).map(|i| json!({"parent": if i == 0 { 7 } else { start + i - 1 }, "component": 1, "name": "level"})));
    let deep = placements.len() - 1;
    let reply: Reply = serde_json::from_value(json!({
        "files": [null],
        "placements": placements,
        "rows": [{"name": "a", "defined_in": 3, "passed_to": [3, 3, 3, 3, 3], "kept_own_in": [{"placement": 3, "why": long}]}],
    }))
    .unwrap();
    let l = Listing::of(reply);
    let root = tr!("parameters.all.this_design");
    let top: Vec<&String> = l.names.iter().zip(&l.reply.placements).filter(|(_, p)| p.parent == Some(0)).map(|(n, _)| n).collect();
    assert_eq!(top.iter().collect::<std::collections::BTreeSet<_>>().len(), top.len(), "every link shown apart: {top:?}");
    assert!(top.iter().all(|n| n.starts_with('#')), "told apart at the front, which a menu keeps: {top:?}");
    assert!(l.chain(deep).starts_with(&std::format!("{root} / #10 top / …")), "{}", l.chain(deep));
    assert!(l.names.iter().chain([&l.chain(3)]).all(|n| n.chars().count() < 200), "names stay short");
    let r = &l.reply.rows[0];
    assert!([PASSED, KEPT, DEFINED].iter().all(|c| l.cell(r, *c).chars().count() < 1000), "{}", l.cell(r, PASSED));
    assert!(l.cell(r, PASSED).ends_with(&tr!("parameters.all.more", count = "2")));
}
