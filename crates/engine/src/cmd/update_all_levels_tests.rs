//! `assembly.update_all_levels` on real files: a part, the designs that link it and a master.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use solidcraft_derive::json;
use solidcraft_doc::progress::{Progress, watch};
use solidcraft_io::design_lock::{self, Lock};
use solidcraft_io::vfs;

use super::super::where_used::tests::{open, run, volume};
use super::{Budget, Levels, WindowRun};
use crate::Session;

const ID: &str = "assembly.update_all_levels";

type Hook = Box<dyn FnMut(&str)>;

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Calls the test's hook, when it set one, as the run comes to `stage`.
pub(super) fn at(stage: &str) {
    if let Some(mut hook) = HOOK.take() {
        hook(stage);
        HOOK.set(Some(hook));
    }
}

struct Folder(PathBuf);

impl Folder {
    fn new(case: &str) -> Folder {
        let dir = vfs::temp_dir().join(format!("solidcraft-all-levels-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir.canonicalize().unwrap())
    }
    fn at(&self, name: &str) -> PathBuf {
        self.0.join(format!("{name}.sc"))
    }
    /// The bytes of every file in the folder, locks and backups apart.
    fn bytes(&self) -> BTreeMap<String, Vec<u8>> {
        let files = std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().path());
        let designs = files.filter(|p| p.extension().is_some_and(|e| e == "sc" || e == "stl"));
        designs.map(|p| (p.file_stem().unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap())).collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A design made by `steps`, saved at `path`.
fn made(path: &Path, steps: &[(&str, Value)]) -> Session {
    let mut s = Session::default();
    for (id, p) in steps.iter().chain([&("file.save", json!({"path": path}))]) {
        run(&mut s, id, p.clone());
    }
    s
}

/// A 10 × 20 plate `height` high, a user parameter.
fn plate(path: &Path, height: f64) {
    let shape = json!({"length": 10, "width": 20, "height": "h", "body_name": "Plate"});
    made(path, &[("parameters.add", json!({"name": "h", "expression": format!("{height} mm")})), ("solid.box", shape)]);
}

/// A rod in place of the plate: an edge of the plate that a feature uses is gone.
fn rod(path: &Path) {
    made(path, &[("solid.cylinder", json!({"radius": 5, "height": 30, "body_name": "Plate"}))]);
}

/// A design that links `links`, each named after its file. `rounded`: a top edge of the first is.
fn assembly(path: &Path, links: &[PathBuf], rounded: bool) {
    let name = |link: &PathBuf| link.file_stem().unwrap().to_string_lossy().into_owned();
    let placed = |(n, link)| ("component.insert_design", json!({"path": link, "name": name(link), "translate": [n as f64 * 50.0, 0, 0]}));
    let round = ("solid.fillet", json!({"edges": [[5, 0, 30]], "radius": 4}));
    made(path, &links.iter().enumerate().map(placed).chain(rounded.then_some(round)).collect::<Vec<_>>());
}

/// A design `label` with a text in the font file `font`, `tall` high.
fn label(dir: &Folder, font: &Path, tall: &str, bold: bool) {
    let text = json!({"text": "I", "at": [0, 0], "height": "tall", "font": font, "bold": bold});
    let solid = [("sketch.text", text), ("sketch.finish", json!({})), ("solid.extrude", json!({"distance": 1}))];
    let steps = [("parameters.add", json!({"name": "tall", "expression": tall})), ("sketch.create", json!({"plane": "XY"}))];
    made(&dir.at("label"), &steps.into_iter().chain(solid).collect::<Vec<_>>());
}

const FONT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/package-inputs/assets/fonts/biz-udp-gothic/BIZUDPGothic-Regular.ttf"));

fn statuses(r: &Value) -> Vec<(String, String)> {
    let stem = |v: &Value| Path::new(v.as_str().unwrap()).file_stem().unwrap().to_string_lossy().into_owned();
    r["steps"].as_array().unwrap().iter().map(|step| (stem(&step["path"]), stem(&step["status"]))).collect()
}

fn is(r: &Value, wanted: &[(&str, &str)]) {
    assert_eq!(statuses(r), wanted.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>(), "{r}");
}

/// range_box → housing → drawer, with the drawer changed from 30 to 45 mm since housing read it.
fn three_levels(case: &str) -> Folder {
    let dir = Folder::new(case);
    plate(&dir.at("drawer"), 30.0);
    assembly(&dir.at("housing"), &[dir.at("drawer")], false);
    assembly(&dir.at("range_box"), &[dir.at("housing")], false);
    plate(&dir.at("drawer"), 45.0);
    dir
}

/// The window's two runs, each on a copy as its worker makes it.
fn on_copy(s: &Session, given: Option<Box<Levels>>, dry_run: bool) -> (crate::Result<Value>, Option<Box<Levels>>) {
    let mut copy = s.scratch();
    copy.path.clone_from(&s.path);
    copy.levels = Some(WindowRun(given));
    let reply = copy.execute(ID, &json!({"dry_run": dry_run}));
    (reply, copy.levels.take().and_then(|run| run.0))
}

#[test]
fn three_levels_come_up_to_date_and_drive_again() {
    let dir = three_levels("three");
    let before = dir.bytes();
    let mut s = open(&dir.at("range_box"));
    assert!((volume(&mut s) - 6000.0).abs() < 1e-6);
    let dry = run(&mut s, ID, json!({}));
    is(&dry, &[("housing", "planned")]);
    let step = &dry["steps"][0];
    assert_eq!((&step["chain"], &step["why"]), (&json!("housing"), &json!("drawer.sc changed since housing.sc read it")), "{dry}");
    assert!(dir.bytes() == before, "a dry run writes nothing");

    let undo = s.undo.len();
    let real = run(&mut s, ID, json!({"dry_run": false}));
    is(&real, &[("housing", "saved")]);
    assert_eq!((&real["saved"], &real["this_design"]["updated"]), (&json!(1), &json!(["housing"])), "{real}");
    let after = dir.bytes();
    assert!(after["drawer"] == before["drawer"] && after["range_box"] == before["range_box"] && after["housing"] != before["housing"]);
    assert!(dir.0.join("housing.sc.bak").exists(), "Save keeps the version it replaces");
    assert!((volume(&mut s) - 9000.0).abs() < 1e-6);

    // One undo step, for this design only; saved and opened again it holds the new drawer.
    assert_eq!(s.undo.len(), undo + 1);
    run(&mut s, "edit.undo", json!({}));
    assert!((volume(&mut s) - 6000.0).abs() < 1e-6 && dir.bytes() == after);
    run(&mut s, "edit.redo", json!({}));
    run(&mut s, "file.save", json!({}));
    assert!((volume(&mut open(&dir.at("range_box"))) - 9000.0).abs() < 1e-6);

    // Everything is current now: nothing is planned, and nothing written.
    let before = dir.bytes();
    let again = run(&mut s, ID, json!({"dry_run": false}));
    is(&again, &[("housing", "unchanged")]);
    assert!(dir.bytes() == before && s.undo.len() == undo + 1, "{again}");
}

#[test]
fn a_value_passed_from_this_design_drives_through_the_updated_levels() {
    let dir = Folder::new("drive");
    plate(&dir.at("drawer"), 30.0);
    let driving = |design: &str, below: &str, value: &str| {
        let value_is = json!({"name": value, "expression": "30 mm"});
        let link = ("component.insert_design", json!({"path": dir.at(below), "name": below}));
        let passed = json!({"component": below, "set": {"h": value}});
        made(&dir.at(design), &[("parameters.add", value_is), link, ("component.link_parameters", passed)])
    };
    driving("housing", "drawer", "h");
    let mut s = driving("range_box", "housing", "tall");
    let mut part = open(&dir.at("drawer"));
    run(&mut part, "solid.box", json!({"length": 10, "width": 10, "height": 10, "base": [100, 0, 0]}));
    run(&mut part, "file.save", json!({}));

    let kept = run(&mut s, "parameters.change", json!({"name": "tall", "expression": "40 mm"}));
    assert!(kept["link_warnings"].to_string().contains("changed since"), "{kept}");
    run(&mut s, "edit.undo", json!({}));
    is(&run(&mut s, ID, json!({"dry_run": false})), &[("housing", "saved")]);
    run(&mut s, "parameters.change", json!({"name": "tall", "expression": "40 mm"}));
    assert!((volume(&mut s) - 9000.0).abs() < 1e-6, "the new drawer, 40 mm high");
}

#[test]
fn a_design_open_elsewhere_or_unreadable_holds_back_the_ones_above() {
    let dir = three_levels("held");
    assembly(&dir.at("cabinet"), &[dir.at("range_box")], false);
    let mut s = open(&dir.at("cabinet"));
    let before = dir.bytes();
    design_lock::write(&dir.at("housing"), &Lock::mine(design_lock::now_secs())).unwrap();
    let r = run(&mut s, ID, json!({"dry_run": false}));
    is(&r, &[("housing", "left_out"), ("range_box", "held_back")]);
    assert!(r["steps"][1]["why"].as_str().unwrap().contains("housing.sc"), "{r}");
    design_lock::remove(&dir.at("housing"));
    for broken in [None, Some(b"not a design".as_slice())] {
        let drawer = dir.at("drawer");
        broken.map_or_else(|| std::fs::remove_file(&drawer), |bytes| std::fs::write(&drawer, bytes)).unwrap();
        let r = run(&mut s, ID, json!({"dry_run": false}));
        is(&r, &[("housing", "failed"), ("range_box", "held_back")]);
        assert!(r["steps"][0]["why"].as_str().unwrap().contains("drawer"), "{r}");
    }
    let after = dir.bytes();
    assert!(["housing", "range_box", "cabinet"].iter().all(|f| after[*f] == before[*f]));
}

/// A feature that only the new version of the design below breaks: the preview reads the old one
/// and plans the save, and the write finds it, saves nothing there and nothing above.
#[test]
fn a_failure_the_preview_cannot_see_stops_the_write_there() {
    let dir = three_levels("late");
    assembly(&dir.at("range_box"), &[dir.at("housing")], true);
    assembly(&dir.at("cabinet"), &[dir.at("range_box")], false);
    rod(&dir.at("drawer"));
    let (before, mut s) = (dir.bytes(), open(&dir.at("cabinet")));
    is(&run(&mut s, ID, json!({})), &[("housing", "planned"), ("range_box", "planned")]);
    is(&run(&mut s, ID, json!({"dry_run": false})), &[("housing", "saved"), ("range_box", "failed")]);
    let after = dir.bytes();
    assert!(after["housing"] != before["housing"] && after["range_box"] == before["range_box"] && after["cabinet"] == before["cabinet"]);
}

/// What was previewed is what is saved: nothing read may have changed, and a row that was left
/// out stays so.
#[test]
fn a_write_keeps_to_its_preview() {
    let dir = three_levels("preview");
    assembly(&dir.at("cabinet"), &[dir.at("range_box")], false);
    let s = open(&dir.at("cabinet"));
    // A caller kept to this folder, and not the one the process runs in, reads the same files.
    let scoped = |given, dry_run| vfs::scoped(Some(vfs::PathScope::new([dir.0.clone()])), || on_copy(&s, given, dry_run));
    let (dry, levels) = scoped(None, true);
    is(&dry.unwrap(), &[("housing", "planned"), ("range_box", "planned")]);
    plate(&dir.at("drawer"), 50.0);
    let before = dir.bytes();
    let real = scoped(levels, false).0.unwrap();
    is(&real, &[("housing", "left_out"), ("range_box", "held_back")]);
    assert_eq!(real["steps"][0]["why"], "drawer.sc changed since the preview", "{real}");
    assert!(dir.bytes() == before);

    design_lock::write(&dir.at("housing"), &Lock::mine(design_lock::now_secs())).unwrap();
    let (dry, levels) = on_copy(&s, None, true);
    design_lock::remove(&dir.at("housing"));
    let (real, _) = on_copy(&s, levels, false);
    assert_eq!(statuses(&real.unwrap()), statuses(&dry.unwrap()), "the lock is gone, the row stays left out");
    assert!(dir.bytes() == before);

    // Nothing changed: what was planned is saved, and this design is left to the window.
    let (_, levels) = on_copy(&s, None, true);
    let real = on_copy(&s, levels, false).0.unwrap();
    is(&real, &[("housing", "saved"), ("range_box", "saved")]);
    assert_eq!(real["this_design"], json!({"updated": [], "unchanged": [], "failed": []}));
}

#[test]
fn only_the_windows_copy_may_write() {
    let dir = three_levels("copies");
    let before = dir.bytes();
    let s = open(&dir.at("range_box"));
    let write = json!({"dry_run": false});
    assert!(s.scratch().execute(ID, &write).unwrap_err().to_string().contains("can't save other designs"));
    assert!(on_copy(&s, None, false).0.is_err(), "the window's write needs its preview");
    let mut opened = s.scratch();
    run(&mut opened, "doc.open", json!({"path": dir.at("range_box")}));
    assert!(opened.execute(ID, &write).is_err(), "a copy stays one when it opens a design");
    let (mut real, (_, levels)) = (open(&dir.at("range_box")), on_copy(&s, None, true));
    let (_inside, _) = crate::frames::Nested::enter("plugin.run");
    assert!(real.execute(ID, &write).is_err() && on_copy(&s, levels, false).0.is_err(), "nor inside another command");
    assert!(dir.bytes() == before);
}

/// The replay of a write that crashed is a dry run. In a process of its own, as the crash folder
/// is the process's.
#[test]
fn a_replay_of_a_crashed_write_saves_nothing() {
    let reports = Folder::new("crash");
    if let Some(dir) = solidcraft_geom::env::var_os("LEVELS_CRASH_DIR") {
        crate::crash::install(dir.into(), crate::crash::Build { version: "1", commit: "a", built: "b" });
        let dir = three_levels("crashed");
        HOOK.set(Some(Box::new(|stage| assert_ne!(stage, "save"))));
        assert!(open(&dir.at("range_box")).execute(ID, &json!({"dry_run": false})).is_err());
        return;
    }
    let test = "cmd::update_all_levels::tests::a_replay_of_a_crashed_write_saves_nothing";
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    let out = child.args(["--exact", test]).env("SOLIDCRAFT_LEVELS_CRASH_DIR", &reports.0).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let found = crate::crash::list(&reports.0);
    let replay = std::fs::read(reports.0.join(&found[0].id).join("replay.json")).unwrap();
    let replay: Value = serde_json::from_slice(&replay).unwrap();
    assert_eq!(replay["commands"], json!([{"command": ID, "params": {"dry_run": true}}]));
}

/// A file swapped while a design is updated, and put back before the check: one it links, a
/// circuit board it links, its own, or one that was a link to another file it links for that time.
#[test]
fn what_the_update_read_is_what_is_checked() {
    for swapped in [
        "drawer.sc",
        "board.kicad_pcb",
        "housing.sc",
        #[cfg(unix)]
        "shelf.sc",
    ] {
        let dir = three_levels(&format!("swap-{swapped}"));
        let board = |thickness: f64| {
            let edge = r#"(gr_rect (start 0 0) (end 20 10) (layer "Edge.Cuts"))"#;
            std::fs::write(dir.0.join("board.kicad_pcb"), format!("(kicad_pcb (general (thickness {thickness})) {edge})")).unwrap();
        };
        board(2.0);
        plate(&dir.at("shelf"), 20.0);
        let link = |part: &str| ("component.insert_design", json!({"path": dir.at(part), "name": part}));
        made(&dir.at("housing"), &[("doc.open", json!({"path": dir.0.join("board.kicad_pcb")})), link("drawer"), link("shelf")]);
        assembly(&dir.at("range_box"), &[dir.at("housing")], false);
        plate(&dir.at("drawer"), 50.0);
        let (file, kept, other) = (dir.0.join(swapped), dir.0.join("kept"), dir.0.join("other"));
        std::fs::copy(&file, &kept).unwrap();
        if swapped == "board.kicad_pcb" {
            board(3.0);
        } else if swapped == "shelf.sc" {
            std::fs::remove_file(&file).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(dir.at("drawer"), &file).unwrap();
        } else {
            let other = json!({"name": "other", "expression": "1 mm"});
            made(&file, &[("doc.open", json!({"path": file})), ("parameters.add", other)]);
        }
        std::fs::rename(&file, &other).unwrap();
        std::fs::rename(&kept, &file).unwrap();
        let mut s = open(&dir.at("range_box"));
        let before = dir.bytes();
        HOOK.set(Some(Box::new(move |stage| match stage {
            "update" => {
                std::fs::rename(&file, &kept).unwrap();
                std::fs::rename(&other, &file).unwrap();
            }
            "check" => std::fs::rename(&kept, &file).unwrap(),
            _ => {}
        })));
        let r = run(&mut s, ID, json!({"dry_run": false}));
        HOOK.set(None);
        is(&r, &[("housing", "left_out")]);
        assert!(dir.bytes() == before, "{swapped}: {r}");
    }
}

/// A file the preview read is another one by the time the design is saved, though what the update
/// reads has the bytes previewed: a design is replaced by a link to its locked twin, one of two
/// linked parts by a link to the other, or the font goes of a text that follows a parameter.
#[cfg(unix)]
#[test]
fn what_the_preview_read_is_there_for_the_save() {
    for (gone, now) in [("housing.sc", "twin.sc"), ("shelf.sc", "drawer.sc"), ("drawer.sc", "shelf.sc"), ("font.ttf", "")] {
        let dir = three_levels(&format!("there-{gone}"));
        let font = dir.0.join("font.ttf");
        std::fs::write(&font, FONT).unwrap();
        label(&dir, &font, "10 mm", false);
        std::fs::copy(dir.at("drawer"), dir.at("shelf")).unwrap();
        assembly(&dir.at("housing"), &[dir.at("drawer"), dir.at("shelf"), dir.at("label")], false);
        label(&dir, &font, "12 mm", false);
        plate(&dir.at("drawer"), 60.0);
        std::fs::copy(dir.at("drawer"), dir.at("shelf")).unwrap();
        std::fs::copy(dir.at("housing"), dir.at("twin")).unwrap();
        assembly(&dir.at("range_box"), &[dir.at("housing"), dir.at("twin")], false);
        design_lock::write(&dir.at("twin"), &Lock::mine(design_lock::now_secs())).unwrap();
        let (mut s, before) = (open(&dir.at("range_box")), dir.bytes());
        is(&run(&mut s, ID, json!({})), &[("housing", "planned"), ("twin", "left_out")]);
        let (file, other) = (dir.0.join(gone), dir.0.join(now));
        HOOK.set(Some(Box::new(move |stage| {
            if stage == "update" {
                std::fs::remove_file(&file).unwrap();
                if other.is_file() {
                    std::os::unix::fs::symlink(&other, &file).unwrap();
                }
            }
        })));
        let r = run(&mut s, ID, json!({"dry_run": false}));
        HOOK.set(None);
        is(&r, &[("housing", "left_out"), ("twin", "left_out")]);
        assert!(r["steps"][0]["why"].as_str().unwrap().contains(&format!("{gone} changed since the preview")), "{r}");
        assert!(dir.bytes() == before, "{gone}: {r}");
    }
}

/// A design that was left out is moved to where another's save puts its backup: with none there
/// before, with one, or as a file that can't be read. Or it is a link to that backup, or to the
/// design being saved. It is not replaced.
#[test]
fn a_design_moved_onto_a_backup_is_kept() {
    for case in ["none", "there", "unreadable", "linked", "itself"].into_iter().take(if cfg!(unix) { 5 } else { 2 }) {
        let dir = three_levels(&format!("moved-{case}"));
        let (twin, housing, backup) = (dir.at("twin"), dir.at("housing"), dir.0.join("housing.sc.bak"));
        assembly(&twin, &[dir.at("drawer")], false);
        plate(&dir.at("drawer"), 50.0);
        if case == "there" || case == "linked" {
            std::fs::copy(dir.at("range_box"), &backup).unwrap();
        }
        assembly(&dir.at("range_box"), &[dir.at("housing"), dir.at("twin")], false);
        design_lock::write(&twin, &Lock::mine(design_lock::now_secs())).unwrap();
        let (mut s, before) = (open(&dir.at("range_box")), dir.bytes());
        let old = std::fs::read(&backup).ok();
        let (kept, to) = (if matches!(case, "linked" | "itself") { old } else { before.get("twin").cloned() }, backup.clone());
        #[cfg(unix)]
        let mode = |path: &Path, mode| std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        HOOK.set(Some(Box::new(move |stage| match (stage, case) {
            #[cfg(unix)]
            ("update", "linked" | "itself") => {
                std::fs::remove_file(&twin).unwrap();
                std::os::unix::fs::symlink(if case == "linked" { &to } else { &housing }, &twin).unwrap();
            }
            ("update", _) => {
                #[cfg(unix)]
                mode(&twin, if case == "unreadable" { 0 } else { 0o644 });
                std::fs::rename(&twin, &to).unwrap();
            }
            _ => {}
        })));
        let r = run(&mut s, ID, json!({"dry_run": false}));
        HOOK.set(None);
        #[cfg(unix)]
        (case == "unreadable").then(|| mode(&backup, 0o644));
        is(&r, &[("housing", "left_out"), ("twin", "left_out")]);
        let changed = if matches!(case, "linked" | "itself") { "twin.sc changed" } else { "housing.sc.bak changed" };
        assert!(r["steps"][0]["why"].as_str().unwrap().contains(changed), "{case}: {r}");
        assert!(std::fs::read(&backup).ok() == kept && dir.bytes()["housing"] == before["housing"], "{case}");
    }
}

/// A write that may not read a font file that its preview read would set the text in another: one
/// whose folders or servers are not its preview's is refused.
#[test]
fn a_write_with_other_access_than_its_preview_is_refused() {
    let (dir, fonts) = (three_levels("scope"), Folder::new("scope-fonts"));
    let font = fonts.0.join("font.ttf");
    std::fs::write(&font, FONT).unwrap();
    label(&dir, &font, "10 mm", false);
    assembly(&dir.at("housing"), &[dir.at("label")], false);
    assembly(&dir.at("range_box"), &[dir.at("housing")], false);
    label(&dir, &font, "12 mm", false);
    // Without the bodies a design keeps, the text is laid out each time.
    let bare = solidcraft_io::write_design_container(&open(&dir.at("label")).doc).unwrap();
    std::fs::write(dir.at("label"), bare).unwrap();
    let (s, before) = (open(&dir.at("range_box")), dir.bytes());
    let (dry, levels) = on_copy(&s, None, true);
    is(&dry.unwrap(), &[("housing", "planned")]);
    let real = vfs::scoped(Some(vfs::PathScope::new([dir.0.clone()])), || on_copy(&s, levels, false)).0;
    assert!(real.unwrap_err().to_string().contains("preview again") && dir.bytes() == before);
    let levels = on_copy(&s, None, true).1;
    assert!(vfs::allowing_hosts(&["server".to_string()], || on_copy(&s, levels, false)).0.is_err(), "nor with other servers");
    let levels = on_copy(&s, None, true).1;
    vfs::set_network_policy(vfs::NetworkPolicy { allow_all: false, hosts: vec!["server".into()] });
    let real = on_copy(&s, levels, false).0;
    vfs::set_network_policy(vfs::NetworkPolicy::default());
    assert!(real.unwrap_err().to_string().contains("preview again") && dir.bytes() == before, "nor with those of other preferences");
    is(&on_copy(&s, on_copy(&s, None, true).1, false).0.unwrap(), &[("housing", "saved")]);
}

/// Each file is read once by the walk, however many links name it and from however many designs.
#[test]
fn a_file_linked_many_times_is_read_once() {
    let dir = three_levels("once");
    plate(&dir.at("drawer"), 30.0);
    let drawers = vec![dir.at("drawer"); 4];
    assembly(&dir.at("housing"), &drawers, false);
    assembly(&dir.at("range_box"), &[vec![dir.at("housing"); 3], drawers].concat(), false);
    plate(&dir.at("drawer"), 45.0);
    let (mut s, reads) = (open(&dir.at("range_box")), std::rc::Rc::new(std::cell::Cell::new(0)));
    let count = reads.clone();
    HOOK.set(Some(Box::new(move |stage| count.set(count.get() + u32::from(stage == "read")))));
    let r = run(&mut s, ID, json!({}));
    HOOK.set(None);
    is(&r, &[("housing", "planned")]);
    assert_eq!((reads.get(), &r["steps"][0]["others"]), (2, &json!(2)), "{r}");
    is(&run(&mut s, ID, json!({"dry_run": false})), &[("housing", "saved")]);
    assert!((volume(&mut s) - 16.0 * 9000.0).abs() < 1e-6);
}

/// A file that many symbolic links lead to is read once before a save, and not once that is
/// cancelled. The walk reads it once too, whatever extensions importers read it by.
#[cfg(unix)]
#[test]
fn a_file_reached_through_many_links_is_read_once() {
    use super::super::component_link::{FILE_HASH_COMPUTED, forget_file_digests};
    let dir = three_levels("aliases");
    plate(&dir.at("drawer"), 30.0);
    let aliases = ["a.sc", "b.sc", "c.sc", "d.foo", "e.bar"].map(|name| dir.0.join(name));
    aliases.iter().for_each(|alias| std::os::unix::fs::symlink(dir.at("drawer"), alias).unwrap());
    assembly(&dir.at("housing"), &aliases[..3], false);
    assembly(&dir.at("range_box"), &[dir.at("housing")], false);
    plate(&dir.at("drawer"), 45.0);
    let mut s = open(&dir.at("range_box"));
    for (cancel, reads, status) in [(true, 0, "cancelled"), (false, 1, "saved")] {
        let (progress, count) = (Arc::new(Progress::default()), std::rc::Rc::new(std::cell::Cell::new(usize::MAX)));
        let (run, counted) = (progress.clone(), count.clone());
        HOOK.set(Some(Box::new(move |stage| match stage {
            "check" => {
                forget_file_digests(None);
                FILE_HASH_COMPUTED.set(0);
                if cancel {
                    run.cancel();
                }
            }
            "save" => counted.set(FILE_HASH_COMPUTED.get()),
            _ => {}
        })));
        let r = watch(progress, || s.execute(ID, &json!({"dry_run": false}))).unwrap();
        HOOK.set(None);
        is(&r, &[("housing", status)]);
        assert_eq!(if cancel { FILE_HASH_COMPUTED.get() } else { count.get() }, reads, "{r}");
    }

    let mut housing = open(&dir.at("housing"));
    for (link, name) in housing.doc_mut().links.values_mut().zip(["d.foo", "e.bar", "d.foo"]) {
        link.path = name.into();
        link.importer = Some(solidcraft_doc::LinkImporter { format: "none.one".into(), plugin: Some("none".into()), ..Default::default() });
    }
    run(&mut housing, "file.save", json!({}));
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let counted = count.clone();
    HOOK.set(Some(Box::new(move |stage| counted.set(counted.get() + u32::from(stage == "read")))));
    let r = run(&mut s, ID, json!({}));
    HOOK.set(None);
    assert_eq!(count.get(), 2, "{r}");
}

/// A part whose file has the name of the backup in other case, linked through another name. Where
/// the disk ignores case the two are one file, so the design above the part is left out.
#[cfg(unix)]
#[test]
fn a_part_named_as_the_backup_in_other_case_is_kept() {
    let dir = Folder::new("case");
    let (part, alias) = (dir.0.join("housing.sc.BAK"), dir.at("alias"));
    let drawer = |height: f64| {
        plate(&dir.at("drawer"), height);
        std::fs::rename(dir.at("drawer"), &part).unwrap();
    };
    drawer(30.0);
    std::os::unix::fs::symlink(&part, &alias).unwrap();
    assembly(&dir.at("housing"), &[alias], false);
    assembly(&dir.at("range_box"), &[dir.at("housing")], false);
    drawer(45.0);
    let (before, one_file) = (std::fs::read(&part).unwrap(), dir.0.join("housing.sc.bak").exists());
    let r = run(&mut open(&dir.at("range_box")), ID, json!({"dry_run": false}));
    is(&r, &[("housing", if one_file { "left_out" } else { "saved" })]);
    assert!(std::fs::read(&part).unwrap() == before, "{r}");
}

/// A design is left out in the preview already when its backup is a link, here the one its part is
/// linked through, or can't be read; and it stays so when that is gone by the write.
#[cfg(unix)]
#[test]
fn a_backup_that_is_a_link_or_unreadable_is_not_replaced() {
    for (case, why) in [("link", "is a symbolic link"), ("unreadable", "can't be read")] {
        let dir = three_levels(&format!("backup-{case}"));
        let (backup, alias) = (dir.0.join("housing.sc.bak"), dir.at("alias"));
        plate(&dir.at("drawer"), 30.0);
        std::os::unix::fs::symlink(if case == "link" { backup.clone() } else { dir.at("drawer") }, &alias).unwrap();
        if case == "link" {
            std::os::unix::fs::symlink(dir.at("drawer"), &backup).unwrap();
        } else {
            // Larger than any file that is read.
            std::fs::File::create(&backup).unwrap().set_len(1 << 40).unwrap();
        }
        assembly(&dir.at("shelf"), &[alias], false);
        std::fs::rename(dir.at("shelf"), dir.at("housing")).unwrap();
        assembly(&dir.at("range_box"), &[dir.at("housing")], false);
        plate(&dir.at("drawer"), 45.0);
        let (mut s, before) = (open(&dir.at("range_box")), dir.bytes());
        let r = run(&mut s, ID, json!({"dry_run": false}));
        is(&r, &[("housing", "left_out")]);
        assert!(r["steps"][0]["why"].as_str().unwrap().contains(why) && dir.bytes() == before, "{r}");
        let levels = on_copy(&s, None, true).1;
        std::fs::remove_file(&backup).unwrap();
        is(&on_copy(&s, levels, false).0.unwrap(), &[("housing", "left_out")]);
    }
}

/// This design's own update gives no id that an undone edit had, and changes nothing when every
/// link is current.
#[test]
fn ids_of_an_undone_edit_are_not_given_again() {
    let dir = three_levels("ids");
    plate(&dir.at("shelf"), 5.0);
    let linked = |part: &str| ("component.insert_design", json!({"path": dir.at(part), "structure": true}));
    made(&dir.at("range_box"), &[linked("housing")]);
    made(&dir.at("housing"), &[("doc.open", json!({"path": dir.at("housing")})), linked("shelf")]);
    let mut s = open(&dir.at("range_box"));
    let mut undone = || {
        run(&mut s, "component.create", json!({"name": "K", "parent": 0}));
        let (given, _) = (s.doc.next_id, run(&mut s, "edit.undo", json!({})));
        let before = s.doc.clone();
        run(&mut s, ID, json!({"dry_run": false}));
        (given, before, s.doc.clone())
    };
    let (given, before, after) = undone();
    let made: Vec<u64> = after.components.iter().map(|c| c.id).filter(|id| before.components.iter().all(|c| c.id != *id)).collect();
    assert!(!made.is_empty() && made.iter().all(|id| *id >= given), "{made:?} from {given}");
    let (_, before, after) = undone();
    assert!(Arc::ptr_eq(&before, &after));
}

/// A text that follows a parameter is bold, and its font file has no bold face now, or is no font:
/// it was read all the same, so the design above is updated.
#[test]
fn a_font_file_that_lacks_the_face_does_not_stop_an_update() {
    let mut bold = FONT.to_vec();
    // The face says it is bold in its `OS/2` table, whose place is in the font's directory.
    let entry = FONT.windows(4).position(|tag| tag == b"OS/2").unwrap();
    let table = u32::from_be_bytes(FONT[entry + 8..entry + 12].try_into().unwrap()) as usize;
    bold[table + 63] |= 0x20;
    for now in [FONT, b"no font".as_slice()] {
        let dir = three_levels(&format!("face-{}", now.len()));
        let font = dir.0.join("font.ttf");
        std::fs::write(&font, &bold).unwrap();
        label(&dir, &font, "10 mm", true);
        assembly(&dir.at("housing"), &[dir.at("label")], false);
        assembly(&dir.at("range_box"), &[dir.at("housing")], false);
        label(&dir, &font, "12 mm", true);
        std::fs::write(&font, now).unwrap();
        is(&run(&mut open(&dir.at("range_box")), ID, json!({"dry_run": false})), &[("housing", "saved")]);
    }
}

/// Links, names and the reply are charged before they are kept: past the budget the preview stops
/// and says so. A wide tree, and one below a component with a long name.
#[test]
fn a_tree_past_the_budget_stops_the_preview() {
    let dir = three_levels("budget");
    let parts: Vec<PathBuf> = (0..8).map(|n| dir.at(&format!("part{n}"))).collect();
    parts.iter().for_each(|part| plate(part, 5.0));
    assembly(&dir.at("wide"), &parts, false);
    let mut long = open(&dir.at("range_box"));
    long.doc_mut().components.iter_mut().for_each(|c| c.name = "n".repeat(50_000));
    // What a preview kept, given this much.
    let kept = |s: &Session, links, bytes| {
        let mut levels = Levels::new(s, None, Budget { links, bytes })?;
        levels.run(false).map(|()| bytes - levels.budget.bytes)
    };
    for (s, links) in [(open(&dir.at("wide")), 8), (open(&dir.at("range_box")), 2), (long, 2)] {
        let whole = kept(&s, links, 1 << 20).unwrap();
        assert_eq!(kept(&s, links, whole).unwrap(), whole);
        let short = (0..10).map(|tenths| (links, whole * tenths / 10)).chain([(links, whole - 1), (links - 1, whole)]);
        short.for_each(|(links, bytes)| assert!(kept(&s, links, bytes).unwrap_err().to_string().contains("nothing was updated")));
    }
}

/// The progress of a run that is cancelled as it comes to `stage`.
fn cancelled_at(stage: &'static str) -> Arc<Progress> {
    let progress = Arc::new(Progress::default());
    let cancel = progress.clone();
    HOOK.set(Some(Box::new(move |at| {
        if at == stage {
            cancel.cancel();
        }
    })));
    progress
}

/// Cancel as the first file is being saved: that file is saved and listed, and nothing after it.
#[test]
fn a_cancelled_run_lists_what_it_saved() {
    let dir = three_levels("cancel");
    plate(&dir.at("knob"), 5.0);
    assembly(&dir.at("handle"), &[dir.at("knob")], false);
    plate(&dir.at("knob"), 6.0);
    assembly(&dir.at("range_box"), &[dir.at("housing"), dir.at("handle")], false);
    let mut s = open(&dir.at("range_box"));
    let (before, doc) = (dir.bytes(), s.doc.clone());
    let r = watch(cancelled_at("save"), || s.execute(ID, &json!({"dry_run": false}))).unwrap();
    let states = statuses(&r);
    assert_eq!((states[0].1.as_str(), states[1].1.as_str(), &r["cancelled"]), ("saved", "cancelled", &json!(true)), "{r}");
    let after = dir.bytes();
    let written: Vec<_> = before.keys().filter(|f| after[*f] != before[*f]).collect();
    assert_eq!(written, [&states[0].0]);
    assert!(Arc::ptr_eq(&s.doc, &doc) && r["this_design"]["updated"] == json!([]), "this design's update didn't run");

    // Cancel in this design's own update: what was saved is listed, and it stays as it was.
    let r = watch(cancelled_at("this design"), || s.execute(ID, &json!({"dry_run": false}))).unwrap();
    HOOK.set(None);
    assert_eq!((&r["saved"], &r["cancelled"]), (&json!(1), &json!(true)), "{r}");
    assert!(*s.doc == *doc && r["this_design"]["updated"] == json!([]), "{r}");
}

/// A design linked by its own file and by a symbolic link to it in another folder, where its
/// relative links are other files: not written, whichever is met first.
#[cfg(unix)]
#[test]
fn a_design_also_linked_through_a_symbolic_link_is_left_out() {
    let dir = three_levels("alias");
    std::fs::create_dir(dir.0.join("other")).unwrap();
    let alias = dir.0.join("other/housing.sc");
    std::os::unix::fs::symlink(dir.at("housing"), &alias).unwrap();
    plate(&dir.0.join("other/drawer.sc"), 70.0);
    for links in [[dir.at("housing"), alias.clone()], [alias, dir.at("housing")]] {
        assembly(&dir.at("both"), &links, false);
        let before = dir.bytes();
        let r = run(&mut open(&dir.at("both")), ID, json!({"dry_run": false}));
        is(&r, &[("housing", "left_out")]);
        assert!(r["steps"][0]["why"].as_str().unwrap().contains("symbolic link") && dir.bytes()["housing"] == before["housing"], "{r}");
    }
}

#[test]
fn a_save_writes_no_other_file() {
    let dir = three_levels("exports");
    let mut housing = open(&dir.at("housing"));
    run(&mut housing, "document.metadata.set", json!({"key": "also_export", "value": ["stl"]}));
    run(&mut housing, "file.save", json!({}));
    let before = dir.bytes();
    let mut s = open(&dir.at("range_box"));
    let r = run(&mut s, ID, json!({"dry_run": false}));
    is(&r, &[("housing", "saved")]);
    assert!(r["steps"][0]["why"].as_str().unwrap().contains("saved without its exports to .stl"), "{r}");
    assert!(dir.0.join("housing.stl").exists() && before.keys().eq(dir.bytes().keys()));

    // The backup a save makes is another design of the tree, under a name of its own.
    #[cfg(unix)]
    {
        plate(&dir.at("drawer"), 50.0);
        std::os::unix::fs::symlink(dir.0.join("housing.sc.bak"), dir.at("old")).unwrap();
        assembly(&dir.at("both"), &[dir.at("housing"), dir.at("old")], false);
        let before = std::fs::read(dir.0.join("housing.sc.bak")).unwrap();
        let r = run(&mut open(&dir.at("both")), ID, json!({"dry_run": false}));
        assert!(statuses(&r).iter().all(|(_, status)| status == "left_out"), "{r}");
        assert!(std::fs::read(dir.0.join("housing.sc.bak")).unwrap() == before);
    }
}

/// One tree of the generated test: designs 0.. link parts and designs before them.
#[derive(Debug, Default)]
struct Plan {
    changed: BTreeSet<usize>,
    missing: BTreeSet<usize>,
    /// The parts and the designs each design links.
    links: Vec<(BTreeSet<usize>, BTreeSet<usize>)>,
    locked: BTreeSet<usize>,
    rounded: BTreeSet<usize>,
    /// The design whose file was replaced, once linked, by one that links another design.
    replaced: Option<usize>,
}

impl Plan {
    /// What each design should be, found by going over the rules until nothing new comes out.
    fn expected(&self) -> BTreeMap<usize, &'static str> {
        let count = self.links.len();
        let reach = |from: usize| {
            let mut seen = self.links[from].1.clone();
            for _ in 0..count {
                seen = seen.iter().flat_map(|n| &self.links[*n].1).chain(&seen).copied().collect();
            }
            seen
        };
        let mut out: BTreeMap<usize, &'static str> = BTreeMap::new();
        for _ in 0..=count {
            for (n, (parts, below)) in self.links.iter().enumerate() {
                let of = |wanted: &[&str]| below.iter().any(|b| out.get(b).is_some_and(|s| wanted.contains(s)));
                let (changed, missing) = (!parts.is_disjoint(&self.changed), !parts.is_disjoint(&self.missing));
                let stale = changed || missing || self.replaced.is_some_and(|at| below.contains(&at));
                let status = if reach(n).contains(&n) {
                    "left_out"
                } else if below.iter().any(|b| !out.contains_key(b)) {
                    continue;
                } else if of(&["left_out", "failed", "held_back"]) {
                    "held_back"
                } else if !stale && !of(&["planned"]) {
                    "unchanged"
                } else if self.locked.contains(&n) {
                    "left_out"
                } else if missing || (changed && self.rounded.contains(&n)) {
                    "failed"
                } else {
                    "planned"
                };
                out.insert(n, status);
            }
        }
        let seen = reach(count - 1);
        out.into_iter().filter(|(n, _)| seen.contains(n) || *n == count - 1).collect()
    }
}

/// Random trees of design files: a dry run says what the rules above say, in an order that puts
/// each design after the ones it links, and a write changes exactly the files it planned.
#[test]
fn generated_trees_save_exactly_what_they_plan() {
    let mut seed = 7_u64;
    let mut pick = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut seen = BTreeSet::new();
    for case in 0..14 {
        let dir = Folder::new(&format!("tree-{case}"));
        let (part, design) = (|n: usize| dir.at(&format!("part{n}")), |n: usize| dir.at(&format!("design{n}")));
        let mut plan = Plan::default();
        (0..3).for_each(|p| plate(&part(p), 30.0));
        for n in 0..3 + pick(3) {
            let mut links = (BTreeSet::from([pick(3)]), BTreeSet::new());
            if n > 0 {
                links.1 = BTreeSet::from([n - 1 - pick(n.min(2)), pick(n)]);
            }
            if pick(4) == 0 {
                plan.rounded.insert(n);
            }
            let files: Vec<PathBuf> = links.0.iter().map(|p| part(*p)).chain(links.1.iter().map(|d| design(*d))).collect();
            assembly(&design(n), &files, plan.rounded.contains(&n));
            plan.links.push(links);
        }
        let count = plan.links.len();
        assembly(&dir.at("master"), &[design(count - 1)], false);
        if pick(2) == 0 {
            // Linked into a file of its own first: a design can't be saved into a loop.
            let (at, to) = (pick(count - 1), pick(count));
            if at != to {
                assembly(&dir.at("loop"), &[design(to)], false);
                std::fs::rename(dir.at("loop"), design(at)).unwrap();
                (plan.replaced, plan.links[at]) = (Some(at), (BTreeSet::new(), BTreeSet::from([to])));
            }
        }
        for p in 0..3 {
            let fate = pick(8);
            if fate < 3 {
                rod(&part(p));
                plan.changed.insert(p);
            } else if fate == 3 {
                std::fs::remove_file(part(p)).unwrap();
                plan.missing.insert(p);
            }
        }
        if pick(2) == 0 {
            let locked = pick(count);
            design_lock::write(&design(locked), &Lock::mine(design_lock::now_secs())).unwrap();
            plan.locked.insert(locked);
        }

        let wanted: BTreeMap<String, &str> = plan.expected().into_iter().map(|(n, status)| (format!("design{n}"), status)).collect();
        let mut s = open(&dir.at("master"));
        let before = dir.bytes();
        let dry = run(&mut s, ID, json!({}));
        assert!(dir.bytes() == before, "case {case}: a dry run wrote a file");
        let got = statuses(&dry);
        // A design whose loop runs through another one's is held back by it.
        let in_loop = |name: &str, status: &str| plan.replaced.is_some() && status == "held_back" && wanted.get(name) == Some(&"left_out");
        let found: BTreeMap<String, &str> =
            got.iter().map(|(name, status)| (name.clone(), if in_loop(name, status) { "left_out" } else { status.as_str() })).collect();
        assert_eq!((found, got.len()), (wanted.clone(), wanted.len()), "case {case}: {plan:?}\n{dry}");
        let place = |n: usize| got.iter().position(|(name, _)| *name == format!("design{n}"));
        for (n, links) in plan.links.iter().enumerate().filter(|(n, _)| plan.replaced.is_none() && place(*n).is_some()) {
            assert!(links.1.iter().all(|below| place(*below) < place(n)), "case {case}: {got:?}");
        }

        let real = run(&mut s, ID, json!({"dry_run": false}));
        let after = dir.bytes();
        let written: BTreeSet<&String> = before.iter().filter(|(f, bytes)| after[*f] != **bytes).map(|(f, _)| f).collect();
        let planned: BTreeSet<&String> = wanted.iter().filter(|(_, status)| **status == "planned").map(|(f, _)| f).collect();
        assert_eq!(written, planned, "case {case}: {plan:?}\n{real}");
        seen.extend(wanted.values());
        seen.extend(dry.to_string().contains("link cycle").then_some("a loop"));
    }
    assert_eq!(seen, BTreeSet::from(["a loop", "failed", "held_back", "left_out", "planned", "unchanged"]), "the trees cover every status");
}
