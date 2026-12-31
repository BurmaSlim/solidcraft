use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use serde_json::json;
use solidcraft_engine::Session;

use super::*;
use crate::context_menu::{self, Target as MenuTarget};
use crate::scenario::Harness;

thread_local! {
    /// The next preview waits for this before it starts; with its sender gone it ends without a word.
    pub(super) static GATE: Cell<Option<Receiver<()>>> = const { Cell::new(None) };
    /// The next preview's thread can't start.
    pub(super) static NO_THREAD: Cell<bool> = const { Cell::new(false) };
    /// The next preview's preparation panics with these words, and answers as the engine answers a panic in it.
    pub(super) static PANICS: Cell<Option<String>> = const { Cell::new(None) };
    /// The next preview first takes about 3 MiB of its thread's stack ([`deep`]).
    pub(super) static DEEP: Cell<bool> = const { Cell::new(false) };
    /// What the next command that has run says is wrong.
    pub(super) static AFTER_COMMAND: Cell<Option<String>> = const { Cell::new(None) };
}

fn held() -> Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    GATE.set(Some(rx));
    tx
}

/// A box as high as its parameter `h` (5 mm), saved at `path`.
fn save_part(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut part = Session::default();
    part.execute("parameters.add", &json!({"name": "h", "expression": "5 mm"})).unwrap();
    part.execute("solid.box", &json!({"length": 10, "width": 20, "height": "h", "body_name": "Box"})).unwrap();
    part.execute("file.save", &json!({"path": path})).unwrap();
}

/// A window showing a saved master that passes its `value` (9 mm) to each of `files` as `h`, and the files.
fn window<const N: usize>(files: [&str; N]) -> (Harness, [PathBuf; N]) {
    let mut h = Harness::new();
    let paths = files.map(|file| h.dir.join(file));
    h.app.run("parameters.add", json!({"name": "value", "expression": "9 mm"})).unwrap();
    for (i, path) in paths.iter().enumerate() {
        save_part(path);
        let insert = json!({"path": path, "name": std::format!("Part {i}"), "parameter_expressions": {"h": "value"}});
        h.app.session.execute("component.insert_design", &insert).unwrap();
    }
    h.app.run("file.save", json!({"path": h.dir.join("master.sc")})).unwrap();
    h.frames(2);
    (h, paths)
}

/// Frames until no preview runs.
fn settle(h: &mut Harness) {
    let began = std::time::Instant::now();
    while h.app.write_values.as_ref().is_some_and(|f| f.job.is_some()) {
        assert!(began.elapsed() < std::time::Duration::from_secs(120), "the preview went on");
        std::thread::sleep(std::time::Duration::from_millis(1));
        h.frame();
    }
    h.frames(3);
}

fn opened(h: &mut Harness) {
    open(&mut h.app, None);
    settle(h);
}

fn form(h: &Harness) -> &Form {
    h.app.write_values.as_ref().expect("the dialog is open")
}

fn states(h: &Harness) -> Vec<String> {
    form(h).files().iter().map(|r| r["state"].as_str().unwrap().to_owned()).collect()
}

/// Press the dialog's button, which says `label`.
fn press(h: &mut Harness, label: &str) {
    assert_eq!(h.widgets(tr(label)).len(), 1, "{label} is offered: {:?} {:?}", form(h).error, form(h).reply);
    let at = crate::scenario::handle_at("write_values:ok").unwrap();
    h.step(&json!({"click": [at.x, at.y]})).unwrap();
}

const WRITE: &str = "ui.write_values.write";
const PREVIEW: &str = "ui.write_values.preview";

/// The dialog is drawn, with its closing button.
fn drawn(h: &Harness) -> bool {
    crate::scenario::handle_at("write_values:cancel").is_some() && h.app.write_values.is_some()
}

fn close(h: &mut Harness) {
    let at = crate::scenario::handle_at("write_values:cancel").unwrap();
    h.step(&json!({"click": [at.x, at.y]})).unwrap();
}

fn read(paths: &[PathBuf]) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    paths.iter().map(|p| (std::fs::read(p).unwrap(), std::fs::read(solidcraft_engine::io::backup_path(p)).ok())).collect()
}

/// A preview with a row per file; unticking one asks for a new preview, ticking it again gives Write back; after the new preview Write
/// saves the ticked file alone, and the result names its backup. One undo step; nothing is offered to the session afterwards. With
/// nothing to write, or nothing ticked, the button previews.
#[test]
fn the_dialog_previews_the_ticked_files_and_writes_them() {
    let (mut h, paths) = window(["left/door.sc", "right/door.sc"]);
    let before = read(&paths);
    opened(&mut h);
    let name = |side: &str, state: &str| {
        std::format!("{}: {}", Path::new(side).join("door.sc").display(), solidcraft_ui_text::tr_by_id(&std::format!("ui.write_values.{state}")))
    };
    assert_eq!((states(&h), form(&h).ticked.len()), (vec!["ready".to_owned(); 2], 2));
    assert_eq!(h.widgets(&name("left", "ready")).len(), 1, "told apart by their folders");
    assert_eq!(h.widgets("h: 5 mm → 9 mm").len(), 2);
    h.step(&json!({"widget": name("right", "ready")})).unwrap();
    assert_eq!((h.widgets(tr(PREVIEW)).len(), h.widgets(tr(WRITE)).len()), (1, 0), "what is ticked was not previewed");
    h.step(&json!({"widget": name("right", "ready")})).unwrap();
    assert_eq!((h.widgets(tr(PREVIEW)).len(), h.widgets(tr(WRITE)).len()), (0, 1));
    for side in ["left", "right"] {
        h.step(&json!({"widget": name(side, "ready")})).unwrap();
    }
    press(&mut h, PREVIEW);
    settle(&mut h);
    assert_eq!((states(&h), &form(&h).files()[0]["reason"]), (vec!["left_out".to_owned(); 2], &json!("not_chosen")));
    assert_eq!((h.widgets(tr(PREVIEW)).len(), read(&paths) == before), (1, true), "nothing to write");
    h.step(&json!({"widget": name("left", "left_out")})).unwrap();
    press(&mut h, PREVIEW);
    settle(&mut h);
    let steps = h.app.session.undo.len();
    let offered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = offered.clone();
    let check = move |id: &str, _: &Value, s: &Session| {
        if id == COMMAND {
            seen.store(s.link_values_offered(), std::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    };
    h.app.session.set_command_check(Some(Arc::new(check)));
    press(&mut h, WRITE);
    assert!(offered.load(std::sync::atomic::Ordering::Relaxed), "the command has the preview's plan");
    h.frames(3);
    assert_eq!((states(&h), form(&h).finished(), form(&h).error.as_deref()), (vec!["saved".into(), "left_out".into()], true, None));
    let now = read(&paths);
    assert!(now[0].1.as_ref() == Some(&before[0].0) && now[0].0 != before[0].0 && now[1] == before[1], "one is written, its version kept");
    let backup = solidcraft_engine::io::backup_path(&paths[0]);
    assert_eq!(h.widgets(&std::format!("{}: {}", tr!("ui.write_values.backup"), backup.display())).len(), 1);
    assert_eq!(h.app.session.undo.len(), steps + 1);
    assert!(form(&h).plan.is_none() && h.widgets(tr(WRITE)).is_empty(), "a plan is used once");
    close(&mut h);
    assert!(h.app.write_values.is_none());
}

/// A preview that fails leaves the dialog with the request of the rows it shows: ticking a file again asks for it again.
#[test]
fn a_failed_preview_loses_no_tick() {
    type Break = fn(&mut Harness);
    let breaks: [(&str, Break, Break); 3] = [
        ("refused", |h| h.app.session.set_command_check(Some(Arc::new(|_, _, _| Err("no".into())))), |h| h.app.session.set_command_check(None)),
        ("no thread", |_| NO_THREAD.set(true), |_| ()),
        ("without a word", |_| drop(held()), |_| ()),
    ];
    for (what, broken, mended) in breaks {
        let (mut h, _) = window(["door.sc", "shelf.sc"]);
        opened(&mut h);
        let row = std::format!("shelf.sc: {}", tr!("ui.write_values.ready"));
        h.step(&json!({"widget": row})).unwrap();
        broken(&mut h);
        press(&mut h, PREVIEW);
        settle(&mut h);
        mended(&mut h);
        assert!(form(&h).error.is_some() && form(&h).ticked.len() == 1, "{what}");
        h.step(&json!({"widget": row})).unwrap();
        press(&mut h, PREVIEW);
        settle(&mut h);
        assert_eq!((states(&h), form(&h).ticked.len()), (vec!["ready".to_owned(); 2], 2), "{what}: both are asked for");
    }
}

/// A preview opened for a caller that may read some folders only, or one host for this action only, is the dry run that caller gets.
#[test]
fn a_preview_reads_what_its_caller_may_read() {
    use solidcraft_engine::io::vfs;
    let (mut h, _) = window(["in/door.sc", "out/door.sc"]);
    let inside = vfs::PathScope::new([h.dir.join("in")]);
    vfs::scoped(Some(inside), || {
        opened(&mut h);
        let dry_run = h.app.run(COMMAND, json!({"dry_run": true})).unwrap();
        assert_eq!((states(&h), &form(&h).reply), (vec!["ready".to_owned(), "left_out".to_owned()], &dry_run));
    });
    let door = *h.app.session.doc.links.keys().next().unwrap();
    let mut doc = (*h.app.session.doc).clone();
    doc.links.get_mut(&door).unwrap().path = "//once.example/share/door.sc".into();
    h.app.session.doc = Arc::new(doc);
    let refusal = |h: &mut Harness| {
        opened(h);
        let dry_run = h.app.run(COMMAND, json!({"dry_run": true})).unwrap();
        assert_eq!(form(h).reply, dry_run);
        dry_run["files"].as_array().unwrap().iter().find_map(|f| f["path"].as_str()?.contains("once.example").then(|| f["detail"].clone()))
    };
    let allowed = vfs::allowing_hosts(&["once.example".to_owned()], || refusal(&mut h));
    assert!(allowed.is_some() && allowed != refusal(&mut h));
}

/// Enter is left for whoever else it is for: Command Search runs its command while a preview runs and while Write is offered, and with
/// nothing focused it does not write.
#[test]
fn enter_is_not_taken_from_other_controls_and_does_not_write() {
    let (mut h, paths) = window(["door.sc"]);
    let before = read(&paths);
    // Not by a step or a call, which wait for the preview.
    let enter = |h: &mut Harness| {
        let key = egui::Key::Enter;
        h.frame_with(vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }]);
    };
    let go = held();
    open(&mut h.app, None);
    for running in [true, false] {
        assert_eq!((form(&h).job.is_some(), form(&h).writes()), (running, !running));
        h.app.session.redo.clear();
        let steps = h.app.session.undo.len();
        h.app.start("ui.palette");
        h.app.sbox.text = "undo".into();
        h.frames(4);
        assert!(h.ctx.memory(|m| m.focused().is_some()), "Command Search has the keyboard");
        enter(&mut h);
        h.frames(4);
        assert_eq!((h.app.session.undo.len(), read(&paths) == before), (steps - 1, true), "running {running}: its command ran");
        h.app.run("edit.redo", json!({})).unwrap();
        h.ctx.memory_mut(|m| m.stop_text_input());
        enter(&mut h);
        assert!(h.ctx.memory(|m| m.focused().is_none()), "nothing has the keyboard");
        assert_eq!((form(&h).job.is_some(), form(&h).writes(), read(&paths) == before), (running, !running, true), "nothing pressed");
        let _ = go.send(());
        settle(&mut h);
    }
    // With the keyboard on Write, Enter presses it, as Space does on any button. (The Undo and Redo above made the preview stale.)
    opened(&mut h);
    let ok = crate::scenario::handle_at("write_values:ok").unwrap();
    // The button under it, not a panel that holds it.
    let on_write = |h: &Harness| {
        let focused = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id));
        focused.is_some_and(|r| r.rect.contains(ok) && r.rect.height() < 80.0)
    };
    let tab = egui::Event::Key { key: egui::Key::Tab, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
    let mut tabs = 0;
    while !on_write(&h) && tabs < 1000 {
        h.frame_with(vec![tab.clone()]);
        tabs += 1;
    }
    assert!(on_write(&h) && read(&paths) == before, "{tabs} Tabs");
    enter(&mut h);
    h.frames(2);
    assert_eq!((states(&h), form(&h).error.as_deref()), (vec!["saved".to_owned()], None));
}

/// While a preview runs the design is edited and saved, its tab left and come back to; the Write that follows gives a new preview and
/// writes nothing. Cancel stops a running preview and closes the dialog.
#[test]
fn a_preview_holds_nothing_up_and_a_stale_one_is_made_again() {
    let (mut h, paths) = window(["door.sc"]);
    let before = read(&paths);
    let go = held();
    open(&mut h.app, None);
    h.frames(2);
    assert!(form(&h).job.is_some() && h.widgets(tr(WRITE)).is_empty() && h.widgets(tr(PREVIEW)).is_empty());
    h.app.run("parameters.change", json!({"name": "value", "expression": "8 mm"})).unwrap();
    h.app.run("file.save", json!({})).unwrap();
    crate::documents::open_tab(&mut h.app, Session::default()).unwrap();
    h.frames(2);
    assert!(!drawn(&h) && h.app.write_values.is_some(), "kept, but not shown in another tab");
    go.send(()).unwrap();
    crate::documents::switch(&mut h.app, 0);
    settle(&mut h);
    assert_eq!(form(&h).files()[0]["changes"][0]["new"], "9 mm", "the design as it was when the preview began");
    press(&mut h, WRITE);
    settle(&mut h);
    assert_eq!(form(&h).error.as_deref(), Some(tr!("ui.write_values.stale")));
    assert_eq!((&form(&h).files()[0]["changes"][0]["new"], read(&paths) == before), (&json!("8 mm"), true));
    // A file changed on disk, then the design.
    std::fs::write(&paths[0], [before[0].0.clone(), b" ".to_vec()].concat()).unwrap();
    press(&mut h, WRITE);
    settle(&mut h);
    assert_eq!((form(&h).error.as_deref(), states(&h)), (Some(tr!("ui.write_values.stale")), vec!["left_out".to_owned()]));
    std::fs::write(&paths[0], &before[0].0).unwrap();
    press(&mut h, PREVIEW);
    settle(&mut h);
    assert_eq!((form(&h).error.as_deref(), states(&h)), (None, vec!["ready".to_owned()]));
    h.app.run("parameters.add", json!({"name": "other", "expression": "1 mm"})).unwrap();
    press(&mut h, WRITE);
    settle(&mut h);
    assert!(form(&h).error.is_some() && read(&paths) == before, "nothing written");
    press(&mut h, WRITE);
    h.frames(2);
    assert_eq!(states(&h), ["saved"]);
    // How results are checked, a preference, as it is when the preview starts and when Write does.
    h.app.run("parameters.change", json!({"name": "value", "expression": "7 mm"})).unwrap();
    h.app.preferences.validation = solidcraft_engine::kernel::Validation::EachStep;
    opened(&mut h);
    press(&mut h, WRITE);
    assert_eq!((states(&h), form(&h).error.as_deref()), (vec!["saved".to_owned()], None));
    h.app.run("parameters.change", json!({"name": "value", "expression": "6 mm"})).unwrap();
    opened(&mut h);
    h.app.preferences.validation = solidcraft_engine::kernel::Validation::Off;
    let mut changed = h.app.write_values.take().unwrap();
    write(&mut h.app, &mut changed);
    assert_eq!((changed.error.as_deref(), changed.job.is_some()), (Some(tr!("ui.write_values.stale")), true));
    let _go = held();
    let mut again = changed;
    again.job = None;
    act(&mut h.app, &mut again);
    h.app.write_values = Some(again);
    let progress = form(&h).job.as_ref().unwrap().progress.clone();
    h.frames(2);
    // Not by a step, which waits for the preview.
    let pos = crate::scenario::handle_at("write_values:cancel").unwrap();
    let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
    for event in [egui::Event::PointerMoved(pos), button(true), button(false)] {
        h.frame_with(vec![event]);
    }
    h.frames(2);
    assert!(h.app.write_values.is_none() && progress.is_cancelled());
}

/// Each preference a preview reads, changed between the preview and Write: nothing is written and it previews again; Write then writes.
/// They are process-wide and other tests change them, so this runs in a process of its own.
#[test]
fn a_preference_changed_after_the_preview_writes_nothing_and_previews_again() {
    const ALONE: &str = "SOLIDCRAFT_WRITE_VALUES_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let name = std::format!("{}::a_preference_changed_after_the_preview_writes_nothing_and_previews_again", module_path!());
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        let out = child.args(["--exact", name.split_once("::").unwrap().1, "--nocapture"]).env(ALONE, "1").output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
        return;
    }
    let changed = [
        json!({"validation": "off"}),
        json!({"max_design_file_mb": 1024}),
        json!({"max_step_file_mb": 1024}),
        json!({"max_sketch_points": 50_000}),
        json!({"heal_tolerance_defects": false}),
    ];
    for preference in changed {
        let (mut h, paths) = window(["door.sc"]);
        let before = read(&paths);
        opened(&mut h);
        let set = h.call("ui.prefs", preference.clone());
        assert!(set["error"].is_null(), "{set}");
        press(&mut h, WRITE);
        assert!(form(&h).error.as_deref() == Some(tr!("ui.write_values.stale")) && read(&paths) == before, "{preference}");
        settle(&mut h);
        assert_eq!((states(&h), read(&paths) == before), (vec!["ready".to_owned()], true), "{preference}: previewed again");
        press(&mut h, WRITE);
        h.frames(2);
        assert_eq!(states(&h), ["saved"], "{preference}");
    }
}

/// The dialog is its design's: not shown over another tab, gone with its tab or when the tab's design is replaced or an earlier one is
/// restored there, its preview stopped; opened on a second tab the first is gone. Two tabs of one sample are two.
#[test]
fn the_dialog_belongs_to_one_tab_and_its_design() {
    type Leave = fn(&mut Harness);
    let leaves: [(&str, Leave); 5] = [
        ("its tab is closed behind another", |h| {
            crate::documents::open_tab(&mut h.app, Session::default()).unwrap();
            crate::documents::close(&mut h.app, 0, true);
        }),
        ("the last tab is closed", |h| crate::documents::close(&mut h.app, 0, true)),
        ("another design is opened in it", |h| {
            let path = h.dir.join("door.sc");
            h.app.run("doc.open", json!({"path": path, "discard": true})).unwrap();
        }),
        ("its file is read again", |h| drop(h.app.run("file.revert_saved", json!({})).unwrap())),
        ("it is the copy of a design whose other tab stays", |h| {
            let twin = h.app.session.scratch();
            crate::documents::open_tab(&mut h.app, twin).unwrap();
            assert_eq!(h.app.session.document_id, form(h).document, "as two tabs of one sample");
            h.frames(2);
            assert!(!drawn(h), "not shown in the other's tab");
            crate::documents::close(&mut h.app, 0, true);
        }),
    ];
    for (what, leave) in leaves {
        let (mut h, _) = window(["door.sc"]);
        let _go = held();
        open(&mut h.app, None);
        h.frames(2);
        let progress = form(&h).job.as_ref().unwrap().progress.clone();
        leave(&mut h);
        assert!(h.app.write_values.is_none() && progress.is_cancelled(), "{what}");
    }
    // A checkpoint of the design before: the design it put away is not the dialog's.
    let (mut h, _) = window(["door.sc"]);
    let blank = h.dir.join("blank.sc");
    save_part(&blank);
    let at = h.app.run("edit.checkpoint", json!({})).unwrap()["checkpoint"].clone();
    h.app.run("doc.open", json!({"path": blank, "discard": true})).unwrap();
    h.app.run("parameters.add", json!({"name": "value", "expression": "9 mm"})).unwrap();
    let door = h.dir.join("door.sc");
    h.app.run("component.insert_design", json!({"path": door, "name": "Door", "parameter_expressions": {"h": "value"}})).unwrap();
    opened(&mut h);
    h.app.session.execute("edit.restore_checkpoint", &json!({"checkpoint": at})).unwrap();
    h.frame();
    assert!(h.app.write_values.is_none(), "not the design it was opened on");
    // A second tab's.
    opened(&mut h);
    let _go = held();
    open(&mut h.app, None);
    let first = form(&h).job.as_ref().unwrap().progress.clone();
    let twin = h.app.session.scratch();
    crate::documents::open_tab(&mut h.app, twin).unwrap();
    let before = form(&h).tab;
    opened(&mut h);
    assert!(form(&h).tab != before && first.is_cancelled());
    crate::documents::switch(&mut h.app, 0);
    h.frames(2);
    assert!(!drawn(&h) && h.app.write_values.is_some());
}

/// In `h`'s state the dialog doesn't open, and an open one starts no preview and no write; the status line says why (`key`). The command
/// itself would run.
fn refused(h: &mut Harness, paths: &[PathBuf], key: &str, what: &str) {
    let before = read(paths);
    let says = solidcraft_ui_text::tr_by_id(&std::format!("ui.write_values.{key}")).to_owned();
    let why = |app: &mut SolveApp| app.status.take().map(|s| s.0);
    h.app.status = None;
    let mut form = h.app.write_values.take().unwrap_or_else(|| panic!("{what}: {:?}", h.app.status));
    open(&mut h.app, None);
    assert!(h.app.write_values.is_none(), "{what}");
    assert_eq!(why(&mut h.app), Some(says.clone()), "{what}");
    for ticked in [form.ready(), BTreeSet::new()] {
        form.ticked = ticked;
        act(&mut h.app, &mut form);
        assert!(form.job.is_none() && form.plan.is_some() && form.error.is_none(), "{what}");
        assert_eq!(why(&mut h.app), Some(says.clone()), "{what}");
    }
    assert_eq!(read(paths), before, "{what}");
    assert!(h.app.run(COMMAND, json!({"dry_run": true})).is_ok(), "{what}: the window's own rules let it run");
    h.app.write_values = Some(form);
}

/// In each state that a later step may take back the dialog doesn't open, and an open one starts no preview and no write; the status
/// line says why. The command itself would run.
#[test]
fn nothing_is_previewed_or_written_from_a_design_a_later_step_may_take_back() {
    type Enter = fn(&mut Harness);
    fn edit_block(h: &mut Harness) {
        let id = h.app.session.doc.features.iter().find(|f| f.name.contains("Block")).map(|f| f.id).unwrap();
        h.app.edit_feature(id);
        assert!(h.app.editing_state.is_some() && h.app.dialog.as_ref().is_some_and(|d| d.editing.is_some()));
        assert!(h.app.session.doc.marker.is_some(), "the timeline is rolled back");
    }
    let states: [(&str, &str, Enter); 13] = [
        ("editing", "a feature editor", edit_block),
        ("editing", "one being prepared", |h| {
            let id = h.app.session.doc.features.iter().find(|f| f.name.contains("Block")).map(|f| f.id).unwrap();
            let index = h.app.session.doc.feature_index(id).unwrap();
            h.app.prepare_feature_edit(id, index, None);
        }),
        ("editing", "an editor without a preview", |h| {
            edit_block(h);
            h.app.editing_state = None;
        }),
        ("editing", "an editor whose dialog is put aside", |h| {
            edit_block(h);
            h.app.dialog = None;
        }),
        ("sketching", "a sketch", |h| drop(h.app.run("sketch.create", json!({"plane": "XY"})).unwrap())),
        ("sketching", "a sketch from inside a feature's dialog", |h| {
            let d = crate::dialogs::Dialog::for_command(&h.app, "solid.extrude").unwrap();
            crate::command_sketch::begin(&mut h.app, d, None);
        }),
        ("sketching", "a sketch's text", |h| {
            h.app.run("sketch.create", json!({"plane": "XY"})).unwrap();
            crate::sketch_text::place(&mut h.app, Default::default(), 5.0);
            assert!(crate::sketch_text::editing(&h.app));
            h.app.session.active_sketch = None;
        }),
        ("dragging", "a drawing's object held", |h| {
            crate::dim_view::begin_drag(&h.app, crate::dim_view::Dragged::Drawing(1), Default::default(), Default::default());
        }),
        ("dragging", "a part held", |h| h.app.viewport.occurrence_drag = Some(crate::occurrence_drag::Drag::held())),
        ("dragging", "a jointed part held", |h| h.app.viewport.joint_drag = Some(crate::joint_drag::Drag::held())),
        ("dragging", "a joint's handle held", |h| {
            h.app.viewport.joint_handles = Some(crate::joint_handles::Mode::held(h.app.session.doc.clone(), h.app.session.history_traversals()));
        }),
        ("parameters", "parameters applied live", |h| crate::params_dialog::applied_live(&mut h.app, "value", "7 mm", "9 mm")),
        ("parameters", "parameters being applied", |h| {
            crate::params_dialog::open(&mut h.app);
            h.app.params.as_mut().unwrap().applying.insert("value".into(), "9 mm".into());
        }),
    ];
    for (n, (key, what, enter)) in states.into_iter().enumerate() {
        let (mut h, paths) = window(["door.sc"]);
        h.app.run("solid.box", json!({"length": 10, "width": 10, "height": 10, "name": "Block"})).unwrap();
        opened(&mut h);
        enter(&mut h);
        refused(&mut h, &paths, key, &std::format!("{what} {n}"));
        crate::dim_view::drag_end();
    }
}

/// While a command's change of the design shown computes or waits its turn, whoever asked for it, nothing is opened, previewed or
/// written, and the status line says to wait; once it has ended, all three work again. Requests that change nothing are not waited for.
#[test]
fn nothing_is_previewed_or_written_while_a_change_of_the_design_computes_or_waits() {
    type Step = fn(&mut Harness);
    fn request(method: &str, params: Value) -> crate::control::ControlRequest {
        crate::control::ControlRequest::new(method, params).0
    }
    fn undo() -> crate::control::ControlRequest {
        request("engine.execute", json!({"command": "edit.undo"}))
    }
    let members: [(&str, Step, Step); 22] = [
        ("a history command computing", |h| h.app.deferred = Some(crate::deferred::Deferred::held("parameters.change").0), |h| h.app.deferred = None),
        ("one waiting its turn", |h| h.app.deferred_queue.push(("timeline.roll_to".into(), json!({}), 1)), |h| h.app.deferred_queue.clear()),
        (
            "a command started once the marker is back",
            |h| h.app.start_after_roll = Some(("solid.extrude".into(), None)),
            |h| h.app.start_after_roll = None,
        ),
        ("Play History", |h| h.app.timeline_playback = Some(crate::timeline::Playback::held()), |h| h.app.timeline_playback = None),
        ("a delete being checked", |h| h.app.delete_check = Some(crate::deferred::DeleteCheck::held()), |h| h.app.delete_check = None),
        (
            "a dialog's OK",
            |h| {
                let (done, cmds) = (std::sync::mpsc::channel().1, vec![("solid.box".into(), json!({}))]);
                let (started, progress, quality) = (crate::now_ms(), Default::default(), Default::default());
                h.app.applying = Some(crate::dialogs::Applying { done, ready: None, seen: true, started, cmds, progress, quality });
            },
            |h| h.app.applying = None,
        ),
        (
            "an agent's change computing",
            |h| h.app.control_job = Some(crate::control_job::ControlJob::held(request("engine.execute", json!({"command": "solid.box"})))),
            |h| h.app.control_job = None,
        ),
        (
            "a chat's change computing",
            |h| h.app.chat_jobs.job = Some(crate::control_job::ControlJob::held(request("engine.batch", json!({"commands": []})))),
            |h| h.app.chat_jobs.job = None,
        ),
        ("an Undo held", |h| h.app.control_held.push_back(undo()), |h| h.app.control_held.clear()),
        ("a chat's Undo held", |h| h.app.chat_jobs.held.push_back(undo()), |h| h.app.chat_jobs.held.clear()),
        (
            "a script held",
            |h| h.app.control_held.push_back(request("engine.script", json!([{"command": "edit.redo"}]))),
            |h| h.app.control_held.clear(),
        ),
        (
            "a checkpoint restored",
            |h| h.app.control_held.push_back(request("engine.execute", json!({"command": "edit.restore_checkpoint", "params": {"checkpoint": 1}}))),
            |h| h.app.control_held.clear(),
        ),
        ("a document replaced", |h| h.app.control_held.push_back(request("document.import", json!({}))), |h| h.app.control_held.clear()),
        (
            "a joint drive finished",
            |h| h.app.control_held.push_back(request(crate::control_joint_drive::METHOD, json!({"action": "finish"}))),
            |h| h.app.control_held.clear(),
        ),
        (
            "the agent pointer acting",
            |h| h.app.agent.hold(request("engine.execute", json!({"command": "solid.box"})), h.app.session.uid),
            |h| h.app.agent = Default::default(),
        ),
        (
            "a file inserted",
            |h| {
                let mut insert = crate::file_load::Request::new("part.step", crate::file_load::Kind::Insert);
                insert.tab = Some(h.app.docs.current_tab());
                h.app.file_load.hold(insert);
            },
            |h| h.app.file_load = Default::default(),
        ),
        (
            "Update Links of this saved design",
            |h| {
                let mut update = crate::file_load::Request::new("", crate::file_load::Kind::UpdateLinks);
                update.design = h.app.session.path.clone();
                h.app.file_load.hold(update);
            },
            |h| h.app.file_load = Default::default(),
        ),
        (
            "the links of an assembly whose part is edited in place",
            |h| crate::edit_in_place::hold_refresh(&mut h.app, true),
            |h| crate::edit_in_place::hold_refresh(&mut h.app, false),
        ),
        ("a Form's repair", |h| crate::forms_prototype::hold_repair(&mut h.app, true), |h| crate::forms_prototype::hold_repair(&mut h.app, false)),
        (
            "a picture imported as a surface",
            |h| crate::render_workspace::library::hold_import(&mut h.app, true),
            |h| crate::render_workspace::library::hold_import(&mut h.app, false),
        ),
        (
            "a plugin's run",
            |h| h.app.control_held.push_back(request("engine.execute", json!({"command": "plugin.run", "params": {}}))),
            |h| h.app.control_held.clear(),
        ),
        (
            "a design opened",
            |h| h.app.control_held.push_back(request("engine.execute", json!({"command": "doc.open", "params": {}}))),
            |h| h.app.control_held.clear(),
        ),
    ];
    let (mut h, paths) = window(["door.sc"]);
    opened(&mut h);
    for (what, enter, leave) in members {
        enter(&mut h);
        refused(&mut h, &paths, "computing", what);
        leave(&mut h);
        assert!(settled(&mut h.app), "{what}: ended, {:?}", h.app.status);
    }
    // Not members: what changes nothing, a checkpoint only dropped, a design opened in a tab of its own, an export.
    let not: [(&str, Step); 6] = [
        ("a read", |h| h.app.control_held.push_back(request("engine.execute", json!({"command": "parameters.list"})))),
        ("a screenshot", |h| h.app.control_held.push_back(request("ui.screenshot", json!({})))),
        ("a joint drive's step", |h| h.app.control_held.push_back(request(crate::control_joint_drive::METHOD, json!({"action": "update"})))),
        ("a checkpoint dropped", |h| {
            h.app
                .control_held
                .push_back(request("engine.execute", json!({"command": "edit.restore_checkpoint", "params": {"checkpoint": 1, "forget": true}})));
        }),
        ("a file opened", |h| h.app.file_load.hold(crate::file_load::Request::new("other.sc", crate::file_load::Kind::Open))),
        ("a sheet exported", |h| {
            let mut export = crate::file_load::Request::new("sheet.pdf", crate::file_load::Kind::ExportSheet);
            export.tab = Some(h.app.docs.current_tab());
            h.app.file_load.hold(export);
        }),
    ];
    for (what, enter) in not {
        enter(&mut h);
        assert!(settled(&mut h.app), "{what}: {:?}", h.app.status);
    }
}

/// Whatever fails, the dialog stays with the reason, Preview again and Close: a preview the host's check refuses, one that ends without a
/// word, one whose preparation panics, a component that is gone; a write the window, the host's check or the command refuses, before or after the files were saved.
#[test]
fn every_failure_is_shown_with_a_way_on() {
    let said = |h: &mut Harness, what: &str, why: &str| {
        h.frames(2);
        let error = form(h).error.clone().unwrap_or_default();
        assert!(error.contains(why), "{what}: {error}");
        assert!(!h.widgets(&shown(&error)).is_empty(), "{what}: shown");
        assert_eq!((h.widgets(tr(PREVIEW)).len(), drawn(h)), (1, true), "{what}");
        assert!(h.app.session.command_check().is_some() || form(h).plan.is_none(), "{what}");
    };
    let refuse = |h: &mut Harness| h.app.session.set_command_check(Some(Arc::new(|_, _, _| Err("not on this host".into()))));
    let (mut h, paths) = window(["door.sc"]);
    let before = read(&paths);
    refuse(&mut h);
    opened(&mut h);
    said(&mut h, "a preview the host refuses", "not on this host");
    h.app.session.set_command_check(None);
    drop(held());
    press(&mut h, PREVIEW);
    settle(&mut h);
    said(&mut h, "a preview that ends without a word", tr!("ui.write_values.stopped"));
    NO_THREAD.set(true);
    press(&mut h, PREVIEW);
    settle(&mut h);
    said(&mut h, "a preview whose thread can't start", "no threads left");
    h.app.write_values.as_mut().unwrap().request["component"] = json!(999);
    press(&mut h, PREVIEW);
    settle(&mut h);
    said(&mut h, "a component that is gone", "999");
    // A preview whose preparation panics says what the panic said; Close closes, and Preview again makes the preview.
    let panicked = solidcraft_engine::EngineError::Internal("component.write_link_values".into(), "a test's panic".into()).to_string();
    for way_on in ["Close", "Preview again"] {
        close(&mut h);
        assert!(h.app.write_values.is_none(), "{way_on}: closed");
        PANICS.set(Some("a test's panic".into()));
        opened(&mut h);
        said(&mut h, "a preview that panics", &panicked);
        if way_on == "Preview again" {
            press(&mut h, PREVIEW);
            settle(&mut h);
            assert_eq!((states(&h), form(&h).error.clone()), (vec!["ready".to_owned()], None), "previewed after the panic");
        }
    }
    // Each write that errors: what is said, and whether the file was saved.
    type Break = fn(&mut Harness);
    let breaks: [(&str, &str, bool, Break, Break); 4] = [
        (
            "a host that refuses",
            "not on this host",
            false,
            |h| h.app.session.set_command_check(Some(Arc::new(|_, _, _| Err("not on this host".into())))),
            |h| h.app.session.set_command_check(None),
        ),
        (
            "a file being picked",
            "a file operation is in progress",
            false,
            |h| {
                h.app.services.pick_open = Some(Box::new(|_| Box::pin(std::future::pending())));
                h.app.pick_open(|_, _| {});
                assert!(h.app.file_picker.is_some());
            },
            |h| h.app.file_picker = None,
        ),
        ("an error once the files are saved", "its view is gone", true, |_| AFTER_COMMAND.set(Some("its view is gone".into())), |_| ()),
        (
            "a view that is gone",
            "no open view 987",
            false,
            |h| {
                h.app.session.active_sketch = Some(1);
                h.app.session.sketching_view = Some(987);
            },
            |h| {
                h.app.session.active_sketch = None;
                h.app.session.sketching_view = None;
            },
        ),
    ];
    for (what, why, saved, broken, mended) in breaks {
        let (mut h, paths) = window(["door.sc"]);
        let before = read(&paths);
        opened(&mut h);
        let mut form = h.app.write_values.take().unwrap();
        broken(&mut h);
        write(&mut h.app, &mut form);
        assert!(!h.app.session.link_values_offered(), "{what}");
        mended(&mut h);
        h.app.write_values = Some(form);
        said(&mut h, what, why);
        said(&mut h, what, "Preview again shows how they are now");
        assert_eq!(read(&paths) != before, saved, "{what}");
        press(&mut h, PREVIEW);
        settle(&mut h);
        if saved {
            assert_eq!((states(&h), &read(&paths)[0].1), (vec!["unchanged".to_owned()], &Some(before[0].0.clone())), "{what}: as they are now");
            continue;
        }
        press(&mut h, WRITE);
        h.frames(2);
        assert_eq!(states(&h), ["saved"], "{what}: the way on");
    }
    assert_eq!(read(&paths), before);
    // A save that fails beside one that is written, and the write that answers with a new preview.
    let (mut h, paths) = window(["door.sc", "shelf.sc"]);
    opened(&mut h);
    std::fs::create_dir_all(solidcraft_engine::io::backup_path(&paths[0]).join("in the way")).unwrap();
    press(&mut h, WRITE);
    h.frames(2);
    assert_eq!(states(&h), ["failed", "saved"]);
    let detail = form(&h).files()[0]["detail"].as_str().unwrap().to_owned();
    assert_eq!((h.widgets(&shown(&detail)).len(), h.widgets(tr(PREVIEW)).len(), drawn(&h)), (1, 1, true));
    let row = |file: &str, state: &str| std::format!("{file}: {}", solidcraft_ui_text::tr_by_id(&std::format!("ui.write_values.{state}")));
    assert_eq!((h.widgets(&row("door.sc", "failed")).len(), h.widgets(&row("shelf.sc", "saved")).len()), (1, 1));
    let backup = |path: &Path| solidcraft_engine::io::backup_path(path);
    assert_eq!(h.widgets(&std::format!("{}: {}", tr!("ui.write_values.backup"), backup(&paths[1]).display())).len(), 1);
    std::fs::remove_dir_all(backup(&paths[0])).unwrap();
    press(&mut h, PREVIEW);
    settle(&mut h);
    assert_eq!(states(&h), ["ready", "unchanged"], "the failed file alone is still to write");
    let mut form = h.app.write_values.take().unwrap();
    for reply in [
        json!({"preview": "new", "committed": false, "files": form.reply["files"], "reason": "this design or a file changed"}),
        json!({"preview": null, "committed": false, "files": [], "reason": "cancelled before anything was written"}),
        json!({"preview": "t", "committed": true, "files": [
            {"path": "/a.sc", "state": "saved", "backup": "/a.sc.bak"},
            {"path": "/b.sc", "state": "cancelled"},
        ]}),
    ] {
        form.error = None;
        form.take(reply.clone(), None);
        h.app.write_values = Some(form);
        h.frames(2);
        assert_eq!((h.widgets(tr(PREVIEW)).len(), drawn(&h)), (1, true), "{reply}");
        let backup = std::format!("{}: /a.sc.bak", tr!("ui.write_values.backup"));
        let [a, b] = [("a", "saved"), ("b", "cancelled")]
            .map(|(f, s)| std::format!("{f}.sc: {}", solidcraft_ui_text::tr_by_id(&std::format!("ui.write_values.{s}"))));
        let shown: Vec<_> = reply["reason"].as_str().map_or(vec![&*a, &*b, &*backup], |why| vec![why]);
        for said in shown {
            assert!(!h.widgets(said).is_empty(), "{said}: {reply}");
        }
        form = h.app.write_values.take().unwrap();
    }
}

/// The entries: a linked component that passes values, and the top row when any does; not without values, and not in the browser build.
/// Without values the dialog does not open and says so.
#[test]
fn the_entries_are_there_where_values_are_passed() {
    let (mut h, _) = window(["door.sc"]);
    let door = *h.app.session.doc.links.keys().next().unwrap();
    h.app.run("component.create", json!({"name": "Own"})).unwrap();
    let own = h.app.session.doc.components.iter().find(|c| c.name == "Own").unwrap().id;
    let offered = |h: &Harness| {
        let at = |id| {
            let mut items = context_menu::entries(&h.app, &MenuTarget::Component { id });
            while let Some(item) = items.pop() {
                if item.id == "ui.writeLinkValues" {
                    return Some(item);
                }
                items.extend(item.children);
            }
            None
        };
        [0, door, own].map(|id| at(id).is_some())
    };
    assert_eq!(offered(&h), [true, true, false]);
    context_menu::BROWSER_BUILD.with(|b| b.set(true));
    assert_eq!(offered(&h), [false; 3]);
    context_menu::BROWSER_BUILD.with(|b| b.set(false));
    open(&mut h.app, Some(door));
    assert_eq!(form(&h).request, json!({"component": door}));
    h.app.write_values = None;
    h.app.run("component.link_parameters", json!({"component": door, "set": {"h": null}})).unwrap();
    assert_eq!(offered(&h), [false; 3]);
    open(&mut h.app, None);
    assert!(h.app.write_values.is_none());
    assert_eq!(h.app.status.as_ref().unwrap().0, tr!("ui.write_values.none"));
}

/// A state or a reason this version doesn't know is shown as the command gave it, rows in the command's order.
#[test]
fn rows_are_shown_as_the_command_gave_them() {
    let (mut h, _) = window(["door.sc"]);
    opened(&mut h);
    let files = json!([
        {"path": "/b.sc", "state": "dreaming", "changes": [], "placements": []},
        {"path": "/a.sc", "state": "left_out", "reason": "too_tired", "changes": [], "placements": []},
        {"path": "/c.sc", "state": "left_out", "reason": "too_tired", "detail": "it sleeps", "changes": [], "placements": []},
        {"path": "/d.sc", "state": "left_out", "reason": "signed", "detail": "signed design: not written yet", "changes": [], "placements": []},
    ]);
    h.app.write_values.as_mut().unwrap().take(json!({"preview": "t", "committed": false, "files": files}), None);
    h.frames(2);
    let left_out = tr!("ui.write_values.left_out");
    let at = |h: &Harness, text: &str| h.widget(text).unwrap_or_else(|| panic!("{text}"))[1];
    assert!(at(&h, "b.sc: dreaming") < at(&h, &std::format!("a.sc: {left_out}")));
    for text in ["too_tired", "too_tired: it sleeps", "signed design: not written yet"] {
        assert_eq!(h.widgets(text).len(), 1, "{text}");
    }
    let named = |name: &str| names(&[json!({"path": "/door.sc"}), json!({"path": "/a/door.sc"}), json!({"path": name})]);
    assert_eq!(named("/b/a/door.sc")[2], Path::new("b").join("a").join("door.sc").to_string_lossy(), "as many folders as it takes");
    assert_eq!(named("/c.sc"), ["/door.sc", "a/door.sc", "c.sc"].map(|p| p.replace('/', std::path::MAIN_SEPARATOR_STR)));
}

/// Stack used by recursion: 4 KiB a level.
#[inline(never)]
pub(super) fn deep(levels: usize) -> u8 {
    let frame = std::hint::black_box([levels as u8; 4096]);
    if levels == 0 { frame[0] } else { deep(levels - 1).wrapping_add(frame[levels % 4096]) }
}

/// A design with the user parameter `h` (`own`) and a component `Inner` linking `to`, passing it `h`, saved at `path`.
fn linking(path: &Path, own: &str, to: &Path) {
    let mut s = Session::default();
    s.execute("parameters.add", &json!({"name": "h", "expression": own})).unwrap();
    s.execute("component.insert_design", &json!({"path": to, "name": "Inner", "parameter_expressions": {"h": "h"}})).unwrap();
    s.execute("file.save", &json!({"path": path})).unwrap();
}

/// Three levels are previewed and written: the master passes `h` to `mid.sc`, which passes it to `low.sc`, which passes it to
/// `leaf.sc`; each row in the command's order, a placement in a file shown "in" it and a file's records named. `stuck.sc` is asked two
/// values; `under.sc`, which it links (and the master passes a value to), is left out for it, the reason naming `stuck.sc`.
#[test]
fn three_levels_are_written_and_a_row_left_out_for_its_owner_says_so() {
    let mut h = Harness::new();
    let [leaf, low, mid, under, stuck] = ["leaf.sc", "low.sc", "mid.sc", "under.sc", "stuck.sc"].map(|f| h.dir.join(f));
    save_part(&leaf);
    save_part(&under);
    linking(&low, "6 mm", &leaf);
    linking(&mid, "7 mm", &low);
    linking(&stuck, "6 mm", &under);
    h.app.run("parameters.add", json!({"name": "value", "expression": "9 mm"})).unwrap();
    let links = [(&mid, "Mid", "value"), (&stuck, "Stuck", "value"), (&stuck, "Stuck again", "value + 1 mm"), (&under, "Under", "value")];
    for (path, name, passed) in links {
        h.app.session.execute("component.insert_design", &json!({"path": path, "name": name, "parameter_expressions": {"h": passed}})).unwrap();
    }
    h.app.run("file.save", json!({"path": h.dir.join("master.sc")})).unwrap();
    h.frames(2);
    opened(&mut h);
    let order: Vec<&str> = form(&h).files().iter().filter_map(|r| r["path"].as_str()).collect();
    assert_eq!(order, [&mid, &low, &leaf, &stuck, &under].map(|p| p.to_str().unwrap()));
    assert_eq!(states(&h), ["ready", "ready", "ready", "left_out", "left_out"]);
    let held = format("ui.write_values.held_in", &[("component", &quoted("Inner")), ("file", &quoted("mid.sc"))]);
    let held = format("ui.write_values.asked_by", &[("placements", &held)]);
    let taken = format("ui.write_values.records", &[("files", &quoted("low.sc"))]);
    let owner = form(&h).files()[4]["detail"].as_str().unwrap().to_owned();
    assert!(owner.starts_with("`stuck.sc`, which links it, is not written: `stuck.sc`: "), "{owner}");
    let owner = shown(&owner);
    for text in [&held, &taken, &owner] {
        assert!(!h.widgets(text).is_empty(), "{text} is shown");
    }
    press(&mut h, WRITE);
    h.frames(2);
    assert_eq!(states(&h), ["saved", "saved", "saved", "left_out", "left_out"]);
}

/// The preview's thread has the kernel's stack: a preview that first takes about 3 MiB of it ends, where a thread with 2 MiB would abort.
/// In a process of its own, with 2 MiB for every thread that asks for no size of its own.
#[test]
fn a_preview_runs_on_the_kernels_stack() {
    const ALONE: &str = "SOLIDCRAFT_WRITE_VALUES_STACK";
    if std::env::var_os(ALONE).is_none() {
        let name = std::format!("{}::a_preview_runs_on_the_kernels_stack", module_path!());
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        let child = child.args(["--exact", name.split_once("::").unwrap().1, "--nocapture"]).env(ALONE, "1").env("RUST_MIN_STACK", "2097152");
        let out = child.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
        return;
    }
    let (mut h, _) = window(["door.sc"]);
    DEEP.set(true);
    opened(&mut h);
    assert_eq!(states(&h), ["ready"]);
}

/// Two placements ask each of `door.sc` and `other.sc` for different values: each row offers "leave it as it is", where it starts, and
/// each side with its placements. Picking a side previews again at once, and the side shows as chosen. An untick then outlives the
/// next pick: picking a side of `other.sc` leaves `door.sc` out. Write saves `other.sc` alone, and the result says which placement
/// still asks for something else and how to give it its own part.
#[test]
fn a_side_is_picked_kept_through_the_new_preview_and_written() {
    let (mut h, [door, other]) = window(["door.sc", "other.sc"]);
    for (path, name) in [(&door, "Door 7"), (&other, "Other 7")] {
        h.app.session.execute("component.insert_design", &json!({"path": path, "name": name, "parameter_expressions": {"h": "7 mm"}})).unwrap();
    }
    h.app.run("file.save", json!({"path": h.dir.join("master.sc")})).unwrap();
    h.frames(2);
    let before = read(&[door.clone(), other.clone()]);
    opened(&mut h);
    assert_eq!(states(&h), ["left_out", "left_out"]);
    let side = |value: &str, who: &str| {
        format("ui.write_values.side", &[("values", &std::format!("{} {value}", quoted("h"))), ("placements", &quoted(who))])
    };
    for text in [format("ui.write_values.leave", &[("file", &quoted("door.sc"))]), side("9 mm", "Part 0"), side("7 mm", "Door 7")] {
        assert_eq!(h.widgets(&text).len(), 1, "{text} is offered: {:?}", form(&h).reply);
    }
    h.step(&json!({"widget": side("7 mm", "Door 7")})).unwrap();
    settle(&mut h);
    let door_row = form(&h).files()[0].clone();
    assert_eq!((&door_row["state"], &door_row["chosen"], chosen_side(form(&h), &door_row)), (&json!("ready"), &json!(1), Some(1)), "{door_row}");
    // The values written come from the side picked: its placement is named, the other side's is not.
    let asked = |who: &str| format("ui.write_values.asked_by", &[("placements", &quoted(who))]);
    assert_eq!((h.widgets(&asked("Door 7")).len(), h.widgets(&asked("Part 0")).len()), (1, 0));
    h.step(&json!({"widget": std::format!("door.sc: {}", tr!("ui.write_values.ready"))})).unwrap();
    h.step(&json!({"widget": side("7 mm", "Other 7")})).unwrap();
    settle(&mut h);
    let rows = form(&h).files().to_vec();
    assert_eq!((&rows[0]["reason"], &rows[1]["state"]), (&json!("not_chosen"), &json!("ready")), "the untick outlives the pick: {rows:?}");
    assert_eq!(form(&h).ticked, BTreeSet::from([other.display().to_string()]));
    press(&mut h, WRITE);
    h.frames(3);
    assert_eq!(states(&h), ["left_out", "saved"]);
    let now = read(&[door.clone(), other.clone()]);
    assert!(now[0] == before[0] && now[1].0 != before[1].0, "other.sc alone is written");
    let still = format("ui.write_values.still_asks", &[("placement", &quoted("Part 1")), ("values", &std::format!("{} 9 mm", quoted("h")))]);
    let own = format("ui.write_values.own_values", &[("placements", &quoted("Part 1")), ("file", &quoted("other.sc"))]);
    for text in [&still, &own] {
        assert_eq!(h.widgets(text).len(), 1, "{text} is shown");
    }
}

/// A file ticked stays ticked while the file that records it is unticked: `mid.sc`, which passes `h` to `leaf.sc`, unticked, leaves the
/// leaf out for it; ticked again, both are previewed and written.
#[test]
fn an_untick_and_a_tick_again_give_back_the_files_below() {
    let mut h = Harness::new();
    let [leaf, mid] = ["leaf.sc", "mid.sc"].map(|f| h.dir.join(f));
    save_part(&leaf);
    linking(&mid, "7 mm", &leaf);
    h.app.run("parameters.add", json!({"name": "value", "expression": "9 mm"})).unwrap();
    h.app.session.execute("component.insert_design", &json!({"path": mid, "name": "Mid", "parameter_expressions": {"h": "value"}})).unwrap();
    h.app.run("file.save", json!({"path": h.dir.join("master.sc")})).unwrap();
    h.frames(2);
    opened(&mut h);
    let label = |state: &str| std::format!("mid.sc: {}", solidcraft_ui_text::tr_by_id(&std::format!("ui.write_values.{state}")));
    assert_eq!(states(&h), ["ready", "ready"]);
    h.step(&json!({"widget": label("ready")})).unwrap();
    press(&mut h, PREVIEW);
    settle(&mut h);
    assert_eq!(form(&h).files().iter().map(|r| r["reason"].clone()).collect::<Vec<_>>(), [json!("not_chosen"), json!("owner_not_written")]);
    h.step(&json!({"widget": label("left_out")})).unwrap();
    press(&mut h, PREVIEW);
    settle(&mut h);
    assert_eq!(states(&h), ["ready", "ready"], "the leaf comes back with its owner");
    press(&mut h, WRITE);
    h.frames(3);
    assert_eq!(states(&h), ["saved", "saved"]);
}

/// Every text one more frame paints.
fn painted(h: &mut Harness) -> Vec<String> {
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.job.text.clone()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 1000.0));
    let out = h.ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
        h.app.logic(ui.ctx());
        h.app.ui(ui);
    });
    let mut texts = Vec::new();
    out.shapes.iter().for_each(|s| walk(&s.shape, &mut texts));
    texts
}

/// `door.sc` open in a tab behind, with an unsaved edit of its own, which a link of that design records.
fn tab_behind(h: &mut Harness, door: &Path) {
    let mut tab = Session::default();
    tab.execute("doc.open", &json!({"path": door})).unwrap();
    tab.execute("parameters.add", &json!({"name": "extra", "expression": "2 mm"})).unwrap();
    crate::documents::open_tab_behind(&mut h.app, tab).unwrap();
    h.frames(2);
}

fn own(s: &Session, name: &str) -> Option<String> {
    s.doc.own_parameter_values().get(name).cloned()
}

/// A design open in a tab behind, with an unsaved edit of its own: its row says its values change in its tab, and Write sets them there
/// and saves the other file, the row saying so; its file keeps its bytes. Shown, the tab has the new values and its edit, and one Undo
/// there gives back the old values. A call through the control channel gives no tab: the file is left out and keeps its bytes.
#[test]
fn a_tab_is_written_in_its_tab_with_one_undo_step() {
    let (mut h, [door, _]) = window(["door.sc", "shelf.sc"]);
    tab_behind(&mut h, &door);
    let before = read(std::slice::from_ref(&door));
    let control = |h: &mut Harness, params: Value| {
        let (reply, _) = h.call_queued("engine.execute", json!({"command": COMMAND, "params": params}));
        reply["result"].clone()
    };
    let shown = control(&mut h, json!({"dry_run": true}));
    assert_eq!(shown["files"][0]["reason"], "open_in_tab", "{shown}");
    let done = control(&mut h, json!({"preview": shown["preview"]}));
    assert_eq!((&done["files"][0]["reason"], read(std::slice::from_ref(&door))), (&json!("open_in_tab"), before.clone()), "{done}");
    opened(&mut h);
    assert_eq!(states(&h), ["ready", "unchanged"], "the control channel's write saved shelf.sc");
    let label = |state: &str| std::format!("door.sc: {}", solidcraft_ui_text::tr_by_id(&std::format!("ui.write_values.{state}")));
    assert_eq!((h.widgets(&label("ready_in_tab")).len(), h.widgets(tr!("ui.write_values.tab_warning")).len()), (1, 1));
    press(&mut h, WRITE);
    h.frames(3);
    assert_eq!((states(&h), h.widgets(&label("changed_in_tab")).len()), (vec!["changed_in_tab".to_owned(), "unchanged".to_owned()], 1));
    assert_eq!(read(std::slice::from_ref(&door)), before, "its file and its backup keep their bytes");
    crate::documents::switch(&mut h.app, 1);
    h.frames(2);
    assert_eq!((own(&h.app.session, "h"), own(&h.app.session, "extra")), (Some("9 mm".into()), Some("2 mm".into())));
    h.app.run("edit.undo", json!({})).unwrap();
    assert_eq!((own(&h.app.session, "h"), own(&h.app.session, "extra")), (Some("5 mm".into()), Some("2 mm".into())), "one undo step");
}

/// When the command's completion reports an error after it ran, the tab's values are not set; a later write of another selection, from a
/// new preview, does not set them either.
#[test]
fn a_tab_edit_is_never_carried_to_another_write() {
    let (mut h, [door, _]) = window(["door.sc", "shelf.sc"]);
    tab_behind(&mut h, &door);
    opened(&mut h);
    let label = |file: &str, state: &str| std::format!("{file}: {}", solidcraft_ui_text::tr_by_id(&std::format!("ui.write_values.{state}")));
    h.step(&json!({"widget": label("shelf.sc", "ready")})).unwrap();
    press(&mut h, PREVIEW);
    settle(&mut h);
    AFTER_COMMAND.set(Some("the window lost the reply".into()));
    press(&mut h, WRITE);
    h.frames(3);
    let tab_h = |h: &Harness| h.app.docs.background().find_map(|s| own(s, "extra").and(own(s, "h")));
    assert!(tab_h(&h) == Some("5 mm".into()) && form(&h).error.is_some(), "{:?}", form(&h).error);
    h.step(&json!({"widget": label("shelf.sc", "left_out")})).unwrap();
    h.step(&json!({"widget": label("door.sc", "ready_in_tab")})).unwrap();
    press(&mut h, PREVIEW);
    settle(&mut h);
    press(&mut h, WRITE);
    h.frames(3);
    assert_eq!((states(&h), tab_h(&h)), (vec!["left_out".to_owned(), "saved".to_owned()], Some("5 mm".into())), "nothing earlier is adopted");
}

/// No text the window shows holds a backtick, with every kind of row: a tab, a file left out for it (the command's words name files in
/// backticks), a file written for its records, one whose placements ask for different values with a side picked, and after Write.
#[test]
fn the_window_shows_no_backtick() {
    let mut h = Harness::new();
    let [knob, door, leaf, mid, shelf] = ["knob.sc", "door.sc", "leaf.sc", "mid.sc", "shelf.sc"].map(|f| h.dir.join(f));
    for part in [&knob, &leaf, &shelf] {
        save_part(part);
    }
    linking(&door, "5 mm", &knob);
    linking(&mid, "5 mm", &leaf);
    h.app.run("parameters.add", json!({"name": "value", "expression": "9 mm"})).unwrap();
    for (path, name, passed) in [(&door, "Door", "value"), (&mid, "Mid", "value"), (&shelf, "Shelf", "value"), (&shelf, "Shelf 7", "7 mm")] {
        h.app.session.execute("component.insert_design", &json!({"path": path, "name": name, "parameter_expressions": {"h": passed}})).unwrap();
    }
    h.app.run("file.save", json!({"path": h.dir.join("master.sc")})).unwrap();
    h.frames(2);
    tab_behind(&mut h, &door);
    opened(&mut h);
    let reasons: Vec<_> = form(&h).files().iter().map(|r| (r["path"].as_str().unwrap().to_owned(), r["reason"].clone())).collect();
    assert!(reasons.iter().any(|(_, r)| r == "owner_in_tab") && reasons.iter().any(|(_, r)| r == "conflict"), "{reasons:?}");
    let side = format("ui.write_values.side", &[("values", &std::format!("{} 7 mm", quoted("h"))), ("placements", &quoted("Shelf 7"))]);
    h.step(&json!({"widget": side})).unwrap();
    settle(&mut h);
    let ticks = |texts: &[String]| texts.iter().filter(|t| t.contains('`')).cloned().collect::<Vec<_>>();
    assert_eq!(ticks(&painted(&mut h)), Vec::<String>::new(), "{:?}", form(&h).reply);
    press(&mut h, WRITE);
    h.frames(3);
    assert!(states(&h).iter().any(|s| s == "changed_in_tab"), "{:?}", form(&h).reply);
    assert_eq!(ticks(&painted(&mut h)), Vec::<String>::new(), "{:?}", form(&h).reply);
    assert_eq!(shown("`a.sc` and `b` but a lone ` stays"), std::format!("{} and {} but a lone ` stays", quoted("a.sc"), quoted("b")));
}

/// A tab left in Drawing, Render or Forms, idle or holding values typed and not applied, and an idle tab in Model that a window job is
/// aimed at: each is left out, saying to finish there and switch it to Model, and keeps its values. An idle tab in Model is written
/// (`a_tab_is_written_in_its_tab_with_one_undo_step`).
#[test]
fn a_tab_is_written_only_from_model_holding_nothing() {
    for case in ["drawing", "drawing typed", "render", "render typed", "FORM", "FORM typed", "job"] {
        let (place, holding) = case.split_once(' ').map_or((case, false), |(place, _)| (place, true));
        let (mut h, [door, _]) = window(["door.sc", "shelf.sc"]);
        h.app.preferences.keep_work_on_tab_switch = true;
        tab_behind(&mut h, &door);
        crate::documents::switch(&mut h.app, 1);
        let tab = h.app.docs.active_tab();
        match place {
            "FORM" => h.app.ui.tab = place.into(),
            "job" => {}
            _ => crate::workspace::enter(&mut h.app, place).unwrap(),
        }
        holding.then(|| crate::params_dialog::open(&mut h.app));
        h.app.params.iter_mut().for_each(|p| _ = p.editing.insert("h".into(), "7 mm".into()));
        crate::documents::switch(&mut h.app, 0);
        h.app.rebuild_queue.extend((place == "job").then(|| (tab, "edit.undo".to_owned(), json!({}))));
        opened(&mut h);
        press(&mut h, WRITE);
        h.frames(3);
        let row = form(&h).files()[0].clone();
        let said = "being changed in its tab, or not in Model: finish there and switch it to Model first";
        assert_eq!((&row["reason"], &row["detail"]), (&json!("open_in_tab"), &json!(said)), "{case}");
        assert!(h.app.docs.background().any(|s| own(s, "h") == Some("5 mm".into())), "{case}");
    }
}
