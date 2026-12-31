//! Write Values to Design: a form over `component.write_link_values`. Every row, value, state and reason it shows is the command's; it
//! keeps the design it belongs to, the request of the preview it shows, that preview's reply and plan, and the ticks.
//!
//! A preview runs beside the window on a copy of the design and changes nothing. Write runs the command on the window thread, with the
//! preview's plan offered to it, so the files aren't prepared again there; when what the plan was worked out from is not as it was, the
//! dialog starts a new preview instead.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};

use serde_json::{Value, json};
use solidcraft_engine::doc::progress::Progress;
use solidcraft_engine::{LinkValuesCaller, LinkValuesPlan};
use solidcraft_ui_text::{format, tr};

use crate::{SolveApp, ui_kit};

const COMMAND: &str = "component.write_link_values";

/// The reasons whose `detail` says them in full.
const SAID: &[&str] = &[
    "unreadable",
    "kept_bodies",
    "not_as_read",
    "named_otherwise",
    "newer",
    "signed",
    "open_in_tab",
    "configuration",
    "owner_not_written",
    "conflict",
    "not_chosen",
    "does_not_rebuild",
    "not_as_passed",
    "child_not_written",
];

/// The dialog, while it is open.
pub struct Form {
    /// The tab it belongs to, and the design that tab held.
    tab: u64,
    document: String,
    component: Option<u64>,
    /// The request of the preview shown, which a write sends back with its token.
    request: Value,
    reply: Value,
    /// What `reply` would write, until a write uses it up.
    plan: Option<LinkValuesPlan>,
    ticked: BTreeSet<String>,
    error: Option<String>,
    job: Option<Job>,
}

/// A preview running beside the window; dropped, it stops.
struct Job {
    done: Receiver<Result<(Value, Option<LinkValuesPlan>), String>>,
    request: Value,
    progress: Arc<Progress>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.progress.cancel();
    }
}

impl Form {
    fn files(&self) -> &[Value] {
        self.reply["files"].as_array().map_or(&[], Vec::as_slice)
    }

    fn ready(&self) -> BTreeSet<String> {
        self.files().iter().filter(|r| r["state"] == "ready").filter_map(|r| r["path"].as_str().map(str::to_owned)).collect()
    }

    fn finished(&self) -> bool {
        self.reply["committed"] == true
    }

    /// Whether the button writes: what is ticked is what the preview shown would write. Otherwise it previews again.
    fn writes(&self) -> bool {
        self.plan.is_some() && !self.ticked.is_empty() && self.ticked == self.ready()
    }

    /// Show `reply`, with what it would write ticked; `reason`: why it wrote nothing.
    fn take(&mut self, reply: Value, plan: Option<LinkValuesPlan>) {
        self.error = reply["reason"].as_str().map(str::to_owned).or(self.error.take());
        (self.reply, self.plan) = (reply, plan);
        self.ticked = self.ready();
    }
}

/// Why the design shown is not to be previewed or written from now: a command's change of it is still to land, or what it holds may be taken
/// back. Its message's id.
fn unsettled(app: &SolveApp) -> Option<&'static str> {
    let dragged =
        crate::occurrence_drag::active(app) || crate::joint_handles::active(app) || crate::joint_drag::active(app) || crate::dim_view::dragging();
    let drawn = app.session.active_sketch.is_some() || app.inline_sketch.is_some() || crate::sketch_text::editing(app);
    [
        (crate::feature_edit::open(app), "ui.write_values.editing"),
        (drawn, "ui.write_values.sketching"),
        (dragged, "ui.write_values.dragging"),
        (crate::params_dialog::reversible(app), "ui.write_values.parameters"),
        (app.change_waits(), "ui.write_values.computing"),
    ]
    .into_iter()
    .find_map(|(is, why)| is.then_some(why))
}

/// Whether the design shown is settled; the status line says why not.
fn settled(app: &mut SolveApp) -> bool {
    let why = unsettled(app);
    if let Some(why) = why {
        app.set_status(tr(why), true);
    }
    why.is_none()
}

/// Open the dialog for the files `component` links (every direct link when `None`), with its first preview.
pub fn open(app: &mut SolveApp, component: Option<u64>) {
    if !app.session.doc.links.keys().any(|c| app.session.doc.link_passes_values(*c)) {
        app.set_status(tr!("ui.write_values.none"), true);
        return;
    }
    if !settled(app) {
        return;
    }
    let mut form = Form {
        tab: app.docs.active_tab(),
        document: app.session.document_id.clone(),
        component,
        request: component.map_or_else(|| json!({}), |c| json!({"component": c})),
        reply: Value::Null,
        plan: None,
        ticked: BTreeSet::new(),
        error: None,
        job: None,
    };
    let request = form.request.clone();
    preview(app, &mut form, request, None);
    app.write_values = Some(form);
}

/// Start a preview of `request`, saying `why`; `form` keeps the one it shows until this one is in.
fn preview(app: &SolveApp, form: &mut Form, request: Value, why: Option<&'static str>) {
    form.error = why.map(|why| tr(why).to_owned());
    form.plan = None;
    let mut copy = app.session.scratch();
    copy.path.clone_from(&app.session.path);
    copy.set_validation(app.preferences.validation);
    let progress = Arc::new(Progress::default());
    let (tx, done) = std::sync::mpsc::channel();
    let (watched, asked, caller) = (progress.clone(), request.clone(), LinkValuesCaller::current());
    #[cfg(test)]
    let (gate, panics, deep) = (tests::GATE.take(), tests::PANICS.take(), tests::DEEP.take());
    let work = move || {
        #[cfg(test)]
        if gate.is_some_and(|gate| gate.recv().is_err()) {
            return;
        }
        #[cfg(test)]
        if deep {
            std::hint::black_box(tests::deep(768));
        }
        #[cfg(test)]
        if let Some(words) = panics {
            let _ = tx.send(Err(solidcraft_engine::EngineError::Internal(COMMAND.into(), words).to_string()));
            return;
        }
        let made = solidcraft_engine::doc::progress::watch(watched, || copy.preview_link_values(&caller, &asked));
        let _ = tx.send(made.map_err(|e| e.to_string()));
    };
    // The browser build has no threads.
    #[cfg(target_arch = "wasm32")]
    work();
    #[cfg(not(target_arch = "wasm32"))]
    // A preview evaluates designs: the kernel's stack.
    let started = solidcraft_kernel::kernel_thread("write-link-values").spawn(work);
    #[cfg(test)]
    let started = if tests::NO_THREAD.take() { Err(std::io::Error::other("no threads left")) } else { started };
    #[cfg(not(target_arch = "wasm32"))]
    if let Err(e) = started {
        form.error = Some(format("ui.write_values.not_started", &[("error", &e.to_string())]));
        return;
    }
    form.job = Some(Job { done, request, progress });
}

/// Write what the preview shown says, or preview again when what it was worked out from is not as it was.
fn write(app: &mut SolveApp, form: &mut Form) {
    let Some(plan) = form.plan.take() else { return };
    // As `run` sets it.
    app.session.set_validation(app.preferences.validation);
    if !plan.is_current(&app.session) {
        preview(app, form, form.request.clone(), Some("ui.write_values.stale"));
        return;
    }
    let mut params = form.request.clone();
    params["preview"] = form.reply["preview"].clone();
    app.session.offer_link_values(plan);
    let written = app.run(COMMAND, params);
    app.session.withdraw_link_values();
    form.error = None;
    match written {
        Ok(reply) => form.take(reply, None),
        Err(e) => form.error = Some(format("ui.write_values.maybe_written", &[("error", &e)])),
    }
}

/// Tests: an error for a command that has run.
#[cfg(test)]
pub(crate) fn after_command() -> Result<(), String> {
    tests::AFTER_COMMAND.take().map_or(Ok(()), Err)
}

/// A preview runs for the design shown.
pub(crate) fn previewing(app: &SolveApp) -> bool {
    app.write_values.as_ref().is_some_and(|form| form.job.is_some() && form.tab == app.docs.current_tab())
}

/// Take in a finished preview.
fn poll(ctx: &egui::Context, form: &mut Form) {
    let Some(mut job) = form.job.take() else { return };
    let made = match job.done.try_recv() {
        Err(TryRecvError::Empty) => {
            form.job = Some(job);
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
            return;
        }
        Err(TryRecvError::Disconnected) => Err(tr!("ui.write_values.stopped").to_owned()),
        Ok(made) => made,
    };
    match made {
        Ok((reply, plan)) => {
            form.request = std::mem::take(&mut job.request);
            form.take(reply, plan);
        }
        Err(e) => form.error = Some(e),
    }
}

/// The dialog goes with its tab and with the design that tab held.
pub(crate) fn follow(app: &mut SolveApp) {
    if let Some(form) = &app.write_values
        && crate::documents::document_of_tab(app, form.tab) != Some(form.document.as_str())
    {
        app.write_values = None;
    }
}

/// The dialog, while it is open and its design is shown.
pub fn show(app: &mut SolveApp, ctx: &egui::Context) {
    follow(app);
    let Some(mut form) = app.write_values.take_if(|form| form.tab == app.docs.current_tab()) else { return };
    poll(ctx, &mut form);
    let running = form.job.is_some();
    let ok = match (running, form.writes()) {
        (true, _) => "",
        (false, true) => tr!("ui.write_values.write"),
        (false, false) => tr!("ui.write_values.preview"),
    };
    let close = tr(if running { "ui.write_values.cancel" } else { "ui.write_values.close" });
    let title = tr!("cmd.component_write_link_values");
    let window = ui_kit::Window::new(egui::Id::unique("sc_write_values"), "save", title).cards(2.6).actions(ok, close, None);
    // Enter presses a button that has the focus, as on every button. With nothing focused it writes nothing, and is left for whoever is
    // drawn later.
    let enter = ctx.memory(|m| m.focused().is_none()) && ctx.input(|i| i.key_pressed(egui::Key::Enter));
    let (closed, action) = window.show(ctx, !running && !enter, |ui| {
        ui_kit::text(ui, tr!("ui.write_values.warning"), ui_kit::Text::Note("write_values_warning"));
        if let Some(job) = &form.job {
            let file = job.progress.item().map(|(file, _, _)| std::format!(" {file}")).unwrap_or_default();
            ui_kit::text(ui, &std::format!("{}{file}", tr!("ui.write_values.working")), ui_kit::Text::Hint("write_values_working"));
        }
        ui.add_enabled_ui(!running, |ui| rows(ui, &mut form));
        if let Some(error) = &form.error {
            ui_kit::text(ui, error, ui_kit::Text::Error("write_values_error"));
        }
    });
    for (handle, key) in [("write_values:ok", "dialog:ok"), ("write_values:cancel", "dialog:cancel")] {
        if let Some(at) = crate::scenario::handle_at(key) {
            crate::scenario::publish_handle(handle, at);
        }
    }
    if closed || action == ui_kit::Action::Cancel {
        return;
    }
    if action == ui_kit::Action::Ok {
        act(app, &mut form);
    }
    app.write_values = Some(form);
}

/// The button: write, or preview what is ticked.
fn act(app: &mut SolveApp, form: &mut Form) {
    if !settled(app) {
        return;
    }
    if form.writes() {
        write(app, form);
        return;
    }
    let mut request = form.request.clone();
    if form.ticked != form.ready() {
        request["files"] = json!(form.ticked);
    }
    preview(app, form, request, None);
}

/// Each row's file by its name, with as many of its folders as tell it from a row of the same name.
fn names(rows: &[Value]) -> Vec<String> {
    let paths: Vec<_> = rows.iter().map(|r| std::path::Path::new(r["path"].as_str().unwrap_or_default())).collect();
    let name = |path: &&std::path::Path| {
        let alike = |n: usize| paths.iter().any(|o| o != path && o.components().rev().take(n).eq(path.components().rev().take(n)));
        let whole = path.components().count();
        let shown = (1..whole).find(|n| !alike(*n)).unwrap_or(whole);
        path.components().skip(whole - shown).collect::<std::path::PathBuf>().to_string_lossy().to_string()
    };
    paths.iter().map(name).collect()
}

/// A row's state in words, or as the command gave it.
fn state_text(state: &str) -> &str {
    match state {
        "ready" => tr!("ui.write_values.ready"),
        "unchanged" => tr!("ui.write_values.unchanged"),
        "left_out" => tr!("ui.write_values.left_out"),
        "saved" => tr!("ui.write_values.saved"),
        "failed" => tr!("ui.write_values.failed"),
        "cancelled" => tr!("ui.write_values.cancelled"),
        other => other,
    }
}

/// Why a row is as it is: the command's words, and its reason where those don't say it.
fn why(row: &Value) -> Option<String> {
    let detail = row["detail"].as_str();
    let reason = row["reason"].as_str().filter(|reason| detail.is_none() || !SAID.contains(reason));
    let said: Vec<&str> = reason.into_iter().chain(detail).collect();
    (!said.is_empty()).then(|| said.join(": "))
}

/// A file as a row names it: its name.
fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map_or_else(|| path.to_owned(), |name| name.to_string_lossy().to_string())
}

/// One block per file, in the command's order (every file that links another before it): the command's state and reason, each
/// placement a file holds ("in `a.sc`"), each value old → new, the files whose record it takes in, a tick where a file can be chosen.
fn rows(ui: &mut egui::Ui, form: &mut Form) {
    let finished = form.finished();
    for (i, (row, name)) in form.files().to_vec().iter().zip(names(form.files())).enumerate() {
        let path = row["path"].as_str().unwrap_or_default().to_owned();
        let placements = row["placements"].as_array().cloned().unwrap_or_default();
        // A file below the chosen component is chosen with it.
        let in_scope = form.component.is_none_or(|c| placements.iter().any(|p| p["component"] == c || p["in"].is_string()));
        let choosable = !finished && in_scope && (row["state"] == "ready" || row["reason"] == "not_chosen");
        let records = row["records"].as_array().cloned().unwrap_or_default();
        let only_records = row["state"] == "ready" && row["changes"].as_array().is_none_or(Vec::is_empty) && !records.is_empty();
        ui.push_id(i, |ui| {
            let state = match only_records {
                true => tr!("ui.write_values.records_change"),
                false => state_text(row["state"].as_str().unwrap_or_default()),
            };
            let label = std::format!("{name}: {state}");
            if choosable {
                let mut on = form.ticked.contains(&path);
                let tick = ui_kit::checkbox(ui, &label, &mut on);
                crate::scenario::publish_handle(&std::format!("write_values:file:{i}"), tick.rect.center());
                if on {
                    form.ticked.insert(path);
                } else {
                    form.ticked.remove(&path);
                }
            } else {
                ui_kit::text(ui, &label, ui_kit::Text::NameCell(false));
            }
            for p in placements.iter().filter(|p| p["in"].is_string()) {
                let file = std::format!("`{}`", file_name(p["in"].as_str().unwrap_or_default()));
                let held = format("ui.write_values.held_in", &[("component", p["name"].as_str().unwrap_or_default()), ("file", &file)]);
                ui_kit::text(ui, &held, ui_kit::Text::Hint("write_values_held_in"));
            }
            for change in row["changes"].as_array().into_iter().flatten() {
                let [name, old, new] = ["name", "old", "new"].map(|key| change[key].as_str());
                let change = std::format!("{}: {} → {}", name.unwrap_or_default(), old.unwrap_or("–"), new.unwrap_or_default());
                ui_kit::text(ui, &change, ui_kit::Text::Value("write_values_change", false));
            }
            if !records.is_empty() {
                let files: Vec<String> = records.iter().filter_map(Value::as_str).map(|f| std::format!("`{}`", file_name(f))).collect();
                let taken = format("ui.write_values.records", &[("files", &files.join(", "))]);
                ui_kit::text(ui, &taken, ui_kit::Text::Hint("write_values_records"));
            }
            if let Some(why) = why(row) {
                ui_kit::text(ui, &why, ui_kit::Text::Hint("write_values_detail"));
            }
            if let Some(backup) = row["backup"].as_str() {
                let backup = std::format!("{}: {backup}", tr!("ui.write_values.backup"));
                ui_kit::text(ui, &backup, ui_kit::Text::Hint("write_values_backup"));
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "write_link_values_dialog_tests.rs"]
mod tests;
