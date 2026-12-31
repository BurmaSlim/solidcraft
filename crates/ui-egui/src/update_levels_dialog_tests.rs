use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use serde_json::{Value, json};
use solidcraft_engine::Session;

use super::{Own, State};
use crate::scenario::Harness;

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id} {p}: {e}"))
}

fn plate(path: &Path, height: f64) {
    let mut s = Session::default();
    run(&mut s, "solid.box", json!({"length": 10, "width": 20, "height": height}));
    run(&mut s, "file.save", json!({"path": path}));
}

/// range_box → housing → drawer, open at range_box, with the drawer changed from 30 to 45 mm. With
/// `two`, also range_box → handle → knob, three times, with the knob changed.
struct Tree {
    h: Harness,
    drawer: PathBuf,
    housing: PathBuf,
}

fn tree(two: bool) -> Tree {
    let mut h = Harness::new();
    h.app.home.open = false;
    let at = |name: &str| h.dir.join(format!("{name}.sc"));
    let (drawer, housing) = (at("drawer"), at("housing"));
    let pairs: &[_] = if two { &[("drawer", "housing", 1), ("knob", "handle", 3)] } else { &[("drawer", "housing", 1)] };
    let mut top = Session::default();
    for (part, assembly, times) in pairs {
        plate(&at(part), 30.0);
        let mut s = Session::default();
        for _ in 0..*times {
            run(&mut s, "component.insert_design", json!({"path": at(part)}));
        }
        run(&mut s, "file.save", json!({"path": at(assembly)}));
        run(&mut top, "component.insert_design", json!({"path": at(assembly), "name": assembly}));
    }
    run(&mut top, "file.save", json!({"path": at("range_box")}));
    pairs.iter().for_each(|(part, ..)| plate(&at(part), 45.0));
    let master = at("range_box");
    h.app.run("doc.open", json!({"path": master})).unwrap();
    h.frames(2);
    Tree { h, drawer, housing }
}

impl Tree {
    fn until(&mut self, what: &str, done: impl Fn(&Harness) -> bool) {
        let began = std::time::Instant::now();
        while !done(&self.h) {
            assert!(began.elapsed() < Duration::from_secs(120), "never: {what}; {}", self.texts());
            self.h.frames(1);
            std::thread::sleep(Duration::from_millis(1));
        }
        self.h.frames(2);
    }
    fn texts(&self) -> String {
        format!("{:?}", self.h.app.status)
    }
    fn shows(&mut self, text: &'static str) {
        self.until(text, |h| h.widget(text).is_some());
    }
    /// The window opened from the ribbon's command, with its preview in.
    fn preview(&mut self) {
        self.h.app.start("assembly.update_all_levels");
        self.until("the preview", |h| matches!(&h.app.update_levels, Some(super::Form { state: State::Preview { .. }, armed: true, .. })));
    }
    fn click(&mut self, button: &str) {
        self.h.step(&json!({"click": {"handle": format!("dialog:{button}")}})).unwrap();
    }
    /// As **Update and Save** does: its click in a harness would wait for a worker that is held.
    fn write(&mut self) {
        let mut form = self.h.app.update_levels.take().unwrap();
        let State::Preview { levels, .. } = std::mem::replace(&mut form.state, State::Failed(String::new())) else { panic!("no preview") };
        super::start(&mut self.h.app, form, Some(levels));
    }
    fn held_write(&mut self) -> Sender<()> {
        self.held(Tree::write)
    }
    /// What `begin` starts, held before it begins.
    fn held(&mut self, begin: impl FnOnce(&mut Tree)) -> Sender<()> {
        let (started, at) = channel();
        let (release, gate) = channel();
        self.h.app.file_load.worker_gate = Some((started, gate));
        begin(self);
        at.recv_timeout(Duration::from_secs(60)).unwrap();
        self.h.frames(2);
        release
    }
    fn ended(&mut self) {
        self.until("the end", |h| h.app.file_load.idle() && h.app.update_levels.as_ref().is_none_or(|f| !super::saves(f) && !super::own_due(f)));
    }
    fn housing_bytes(&self) -> Vec<u8> {
        std::fs::read(&self.housing).unwrap()
    }
    fn volume(&mut self) -> f64 {
        run(&mut self.h.app.session, "inspect.measure", json!({}))["total"]["volume_mm3"].as_f64().unwrap()
    }
}

#[test]
fn the_window_previews_saves_and_then_updates_this_design() {
    let mut t = tree(false);
    let (drawer, housing, undo) = (std::fs::read(&t.drawer).unwrap(), t.housing_bytes(), t.h.app.session.undo.len());
    t.preview();
    for text in ["housing.sc", "Will be saved", "drawer.sc changed since housing.sc read it"] {
        t.shows(text);
    }
    assert!(t.h.widget(tr!("ui.update_levels.intro")).is_some(), "it says that files are saved, and not taken back by Undo");
    assert!(t.housing_bytes() == housing, "a preview writes nothing");
    // Enter alone is not Update and Save.
    t.h.step(&json!({"key": "Enter"})).unwrap();
    t.h.frames(3);
    assert!(matches!(t.h.app.update_levels.as_ref().unwrap().state, State::Preview { .. }) && t.h.app.file_load.idle());

    t.click("ok");
    t.ended();
    t.shows("Saved: 1");
    assert!(std::fs::read(&t.drawer).unwrap() == drawer && t.housing_bytes() != housing);
    assert!((t.volume() - 9000.0).abs() < 1e-3);
    assert_eq!(t.h.app.session.undo.len(), undo + 1, "one undo step here");
    assert!(t.texts().contains("Saved: 1 · Update Links done"), "{}", t.texts());
    let saved = t.housing_bytes();
    t.h.app.run("edit.undo", json!({})).unwrap();
    assert!((t.volume() - 6000.0).abs() < 1e-3 && t.housing_bytes() == saved, "Undo is this design's only");
    t.h.app.run("edit.redo", json!({})).unwrap();

    // Everything is current: the window says so and offers no save.
    t.click("cancel");
    t.preview();
    t.shows("Every design below is up to date. Nothing will be saved.");
    assert!(t.h.widget("Update and Save").is_none());
}

/// The progress line names the design, and Cancel once one is saved keeps the other as it was.
#[test]
fn cancel_after_the_first_file_lists_it_and_leaves_the_rest() {
    let mut t = tree(true);
    t.preview();
    let (undo, files) = (t.h.app.session.undo.len(), [t.housing.clone(), t.h.dir.join("handle.sc")]);
    let before = files.each_ref().map(|f| std::fs::read(f).unwrap());
    let changed = move || files.iter().zip(&before).filter(|(f, was)| std::fs::read(f).unwrap() != **was).count();
    // Held at the third part of the second design, until it is cancelled.
    t.h.app.file_load.hold_at = Some(2);
    t.write();
    t.shows("Updating handle.sc, 2 of 2");
    assert_eq!(changed(), 1, "the first is saved by then");
    super::close(&mut t.h.app);
    assert!(super::saving(&t.h.app), "the window stays until the write has stopped");
    t.ended();
    let Some(State::Done { reply, own: Own::Not(_) }) = t.h.app.update_levels.as_ref().map(|f| &f.state) else { panic!("{}", t.texts()) };
    assert_eq!((changed(), &reply["saved"], reply["cancelled"] == true), (1, &json!(1), true), "{reply}");
    t.shows("Saved: 1, Canceled: 1");
    assert_eq!(t.h.app.session.undo.len(), undo, "this design is not updated");
}

#[test]
fn closing_stops_a_write_that_has_not_begun_and_quitting_waits_for_one() {
    let mut t = tree(false);
    let before = t.housing_bytes();
    for quit in [false, true] {
        t.preview();
        let release = t.held_write();
        assert!(t.h.widget("Cancel").is_some() && t.h.widget("Update and Save").is_none());
        if quit {
            t.h.app.quit_requested = true;
            t.h.frames(2);
            assert!(!t.h.app.ready_to_quit(), "a save may be under way");
        } else {
            super::close(&mut t.h.app);
        }
        t.shows("Waiting for the previous operation to stop…");
        release.send(()).unwrap();
        t.ended();
        assert!(t.h.app.update_levels.is_none() && t.housing_bytes() == before, "nothing was saved");
    }
    assert!(t.h.app.ready_to_quit());
}

/// The button that saves comes up where Cancel was: a press on Cancel that is let go once the
/// preview is there saves nothing, and neither does a click made as it comes up.
#[test]
fn a_click_meant_for_cancel_does_not_save() {
    let mut t = tree(false);
    let before = t.housing_bytes();
    let release = t.held(|t| t.h.app.start("assembly.update_all_levels"));
    let at = crate::scenario::handle_at("dialog:cancel").unwrap();
    let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
    t.h.app.synthetic.extend([egui::Event::PointerMoved(at), button(at, true)]);
    t.h.frames(3);
    release.send(()).unwrap();
    while !matches!(t.h.app.update_levels.as_ref().unwrap().state, State::Preview { .. }) {
        t.h.frames(1);
    }
    let save = crate::scenario::handle_at("dialog:ok").unwrap();
    t.h.app.synthetic.extend([button(at, false), egui::Event::PointerMoved(save), button(save, true), button(save, false)]);
    t.h.frames(8);
    assert!(matches!(t.h.app.update_levels.as_ref().unwrap().state, State::Preview { .. }) && t.housing_bytes() == before);
}

/// Edits made while a quit waits for the write to stop are asked about.
#[test]
fn an_edit_made_while_quitting_waits_is_not_lost() {
    let mut t = tree(false);
    t.preview();
    let release = t.held_write();
    crate::documents::request_quit(&mut t.h.app);
    t.h.frames(2);
    t.h.app.run("parameters.add", json!({"name": "x", "expression": "1 mm"})).unwrap();
    release.send(()).unwrap();
    t.ended();
    t.until("the question about the edit", |h| h.app.docs.save_prompt_busy());
    assert!(!t.h.app.quit_requested && !t.h.app.ready_to_quit());
}

/// A design without links, and the command spelled in another way, as the engine takes it: the
/// window opens, and nothing runs on the window thread.
#[test]
fn every_start_of_the_command_opens_the_window() {
    let mut t = tree(false);
    let release = t.held(|t| t.h.app.start(" ASSEMBLY.update_all_levels"));
    t.shows("Reading the levels…");
    release.send(()).unwrap();
    crate::documents::new_tab(&mut t.h.app);
    t.ended();
    t.preview();
    t.shows("Every design below is up to date. Nothing will be saved.");
}

/// A linked file that is gone is named: the designs below it can't be called up to date.
#[test]
fn a_missing_link_is_not_called_up_to_date() {
    let mut t = tree(false);
    std::fs::remove_file(&t.housing).unwrap();
    t.preview();
    t.shows("Nothing will be saved. Each row says why.");
    t.shows("housing: The file is missing.");
}

#[test]
fn links_changed_after_the_preview_ask_for_another_one() {
    let mut t = tree(false);
    let before = t.housing_bytes();
    t.preview();
    let component = *t.h.app.session.doc.links.keys().next().unwrap();
    t.h.app.session.doc_mut().links.get_mut(&component).unwrap().file_sha256 = None;
    t.click("ok");
    t.until("the refusal", |h| h.widget("Preview Again").is_some() && h.app.update_levels.as_ref().is_some_and(|f| f.armed));
    let State::Failed(why) = &t.h.app.update_levels.as_ref().unwrap().state else { panic!() };
    assert!(why.contains("preview again") && t.housing_bytes() == before, "{why}");
    t.click("ok");
    t.shows("Will be saved");

    // Changed while the designs were saved: this design is left as it is, and the summary says so.
    let release = t.held_write();
    t.h.app.session.doc_mut().links.get_mut(&component).unwrap().file_sha256 = Some("other".into());
    let doc = t.h.app.session.doc.clone();
    release.send(()).unwrap();
    t.ended();
    assert!(t.housing_bytes() != before && Arc::ptr_eq(&doc, &t.h.app.session.doc));
    assert!(t.texts().contains("Saved: 1") && t.texts().contains("were not updated: its links changed"), "{}", t.texts());
}

/// With another tab shown the write goes on, and this design is updated when its tab is back, in
/// one step. Closing its tab stops a preview, and a write before the next file.
#[test]
fn the_window_follows_its_tab() {
    let mut t = tree(false);
    t.preview();
    let (tab, before, undo, release) = (t.h.app.docs.active, t.housing_bytes(), t.h.app.session.undo.len(), t.held_write());
    crate::documents::new_tab(&mut t.h.app);
    t.h.frames(2);
    assert!(t.h.app.docs.active != tab && t.h.widget("Cancel").is_none(), "another design is shown");
    release.send(()).unwrap();
    t.until("the save", |h| h.app.file_load.idle());
    assert!(t.housing_bytes() != before && t.h.app.session.doc.links.is_empty());
    crate::documents::switch(&mut t.h.app, tab);
    t.ended();
    assert!((t.volume() - 9000.0).abs() < 1e-3);
    assert_eq!(t.h.app.session.undo.len(), undo + 1, "the app's own reading of changed links adds no step");

    plate(&t.drawer, 50.0);
    let saved = t.housing_bytes();
    t.preview();
    let release = t.held_write();
    crate::documents::close(&mut t.h.app, tab, true);
    t.h.frames(2);
    release.send(()).unwrap();
    t.ended();
    assert!(t.housing_bytes() == saved && t.h.app.update_levels.is_none());
}

/// An insert that waits for another tab to be shown doesn't hold up this design's own update.
#[test]
fn work_waiting_for_another_tab_does_not_hold_up_the_last_step() {
    let mut t = tree(false);
    t.preview();
    let (tab, release, part) = (t.h.app.docs.active, t.held_write(), t.drawer.to_string_lossy().into_owned());
    crate::documents::new_tab(&mut t.h.app);
    crate::file_load::begin_request(&mut t.h.app, crate::file_load::Request::new(&part, crate::file_load::Kind::InsertDesign)).unwrap();
    crate::documents::switch(&mut t.h.app, tab);
    release.send(()).unwrap();
    t.until("the own update", |h| matches!(&h.app.update_levels, Some(super::Form { state: State::Done { own: Own::Updated, .. }, .. })));
    assert!(!t.h.app.file_load.queued_requests().is_empty() && (t.volume() - 9000.0).abs() < 1e-3);
}

/// Left out and held back designs say why, and with nothing else there is no save. The Browser
/// opens the window for the component clicked, and for every link on the top row.
#[test]
fn the_browsers_entries_open_it_and_rows_say_why_nothing_is_saved() {
    let mut t = tree(true);
    let component = *t.h.app.session.doc.links.iter().find(|(_, link)| link.path.contains("housing")).unwrap().0;
    let (mut cabinet, path) = (Session::default(), t.h.dir.join("cabinet.sc"));
    run(&mut cabinet, "component.insert_design", json!({"path": t.housing}));
    run(&mut cabinet, "file.save", json!({"path": path}));
    t.h.app.run("component.insert_design", json!({"path": path})).unwrap();
    std::fs::write(&t.drawer, b"no design").unwrap();
    for (id, rows) in [(component, 1), (0, 3)] {
        let items = crate::context_menu::entries(&t.h.app, &crate::context_menu::Target::Component { id });
        let item = items.iter().find(|item| item.id == "assembly.update_all_levels").unwrap().clone();
        let params = item.params.clone().unwrap_or_default();
        assert!(crate::context_menu_browser::run(&mut t.h.app, &item, &params, &[], egui::Pos2::ZERO));
        t.until("the preview", |h| matches!(h.app.update_levels.as_ref().map(|f| &f.state), Some(State::Preview { .. })));
        let Some(State::Preview { reply, .. }) = t.h.app.update_levels.as_ref().map(|f| &f.state) else { panic!() };
        assert_eq!(super::list(&reply["steps"]).count(), rows, "{reply}");
        assert_eq!(t.h.widget("Update and Save").is_some(), id == 0);
        if id != 0 {
            t.shows("Nothing will be saved. Each row says why.");
        } else {
            t.shows("Held back");
            t.shows("it links housing.sc, which was not updated");
        }
        t.h.step(&json!({"key": "Escape"})).unwrap();
        t.ended();
        assert!(t.h.app.update_levels.is_none());
    }
}

#[test]
fn the_browser_build_writes_nothing_and_says_why() {
    let mut t = tree(false);
    super::open_on(&mut t.h.app, None, true);
    t.h.frames(2);
    assert!(t.h.app.file_load.idle() && t.h.widget("Preview Again").is_none());
    t.shows("Update All Levels saves files beside the open one, so it needs the desktop app.");
}
