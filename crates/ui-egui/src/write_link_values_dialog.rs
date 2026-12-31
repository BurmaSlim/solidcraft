//! Write Values to Design: a form over `component.write_link_values`. Every row, value, state and reason it shows is the command's; it
//! keeps the design it belongs to, the request of the preview it shows, that preview's reply and plan, and the ticks.
//!
//! A preview runs beside the window on a copy of the design and changes nothing. Write runs the command on the window thread, with the
//! preview's plan offered to it, so the files aren't prepared again there; when what the plan was worked out from is not as it was, the
//! dialog starts a new preview instead.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};

use serde_json::{Value, json};
use solidcraft_engine::doc::progress::Progress;
use solidcraft_engine::{LinkValuesCaller, LinkValuesPlan, LinkValuesTab};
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
    "owner_in_tab",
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
    /// The files the user unticked: theirs, as the choices are, kept until ticked again or the dialog closes, whatever a preview answers.
    unticked: BTreeSet<String>,
    /// The side chosen for each file, as the command takes it (`{file, in, component}`), by the file's path: the user's, as `ticked` is,
    /// kept until the user changes it or the dialog closes, whatever a preview answers.
    choices: BTreeMap<String, Value>,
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

    /// Whether the button writes: what is ticked is what the preview shown would write, and it was made with the choices made. Otherwise
    /// it previews again.
    fn writes(&self) -> bool {
        let sent = self.request.get("choices").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        self.plan.is_some() && !self.ticked.is_empty() && self.ticked == self.ready() && sent.iter().eq(self.choices.values())
    }

    /// The request of the next preview, from what the user did alone: every file shown or a side is chosen for, but those unticked, and
    /// the choices made.
    fn asked(&self) -> Value {
        let mut request = self.request.clone();
        if let Some(request) = request.as_object_mut() {
            request.remove("files");
            request.remove("choices");
        }
        if !self.unticked.is_empty() {
            let shown = self.files().iter().filter_map(|r| r["path"].as_str().map(str::to_owned)).chain(self.choices.keys().cloned());
            request["files"] = json!(shown.filter(|f| !self.unticked.contains(f)).collect::<BTreeSet<_>>());
        }
        if !self.choices.is_empty() {
            request["choices"] = Value::Array(self.choices.values().cloned().collect());
        }
        request
    }

    /// Show `reply`, with what it would write ticked; `reason`: why it wrote nothing.
    fn take(&mut self, reply: Value, plan: Option<LinkValuesPlan>) {
        self.error = reply["reason"].as_str().map(str::to_owned).or(self.error.take());
        (self.reply, self.plan) = (reply, plan);
        self.ticked = &self.ready() - &self.unticked;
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
        unticked: BTreeSet::new(),
        choices: BTreeMap::new(),
        error: None,
        job: None,
    };
    let request = form.request.clone();
    preview(app, &mut form, request, None);
    app.write_values = Some(form);
}

/// The designs open in the other tabs, each as the command reads it there and would write it there, with whether the window is changing
/// it.
fn tabs(app: &SolveApp) -> Vec<LinkValuesTab> {
    app.docs.background_slots().filter_map(|slot| LinkValuesTab::of(&slot.session, busy(app, slot))).collect()
}

/// Whether the window is changing the design in the tab `slot`: work kept with it; a load or rebuild queued for it; an assistant's
/// turn on it from anywhere, a sketch refresh of it, or an edit prepared to start in it.
fn busy(app: &SolveApp, slot: &crate::documents::DocSlot) -> bool {
    let (tab, uid) = (slot.tab, slot.session.uid);
    slot.holds_work()
        || app.file_load.holds_tab(tab, slot.session.path.as_deref())
        || app.rebuild_queue.iter().any(|(queued, _, _)| *queued == tab)
        || crate::documents::is_tab_busy_elsewhere(app, tab, uid)
        || app.prepared_edit_starts.contains_key(&uid)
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
    let (watched, asked, caller, given) = (progress.clone(), request.clone(), LinkValuesCaller::current(), tabs(app));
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
        let made = solidcraft_engine::doc::progress::watch(watched, || copy.preview_link_values(&caller, &asked, &given));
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

/// Write what the preview shown says, or preview again when what it was worked out from is not as it was. A tab's values are adopted
/// there before the reply is shown, which then says how each tab ended.
fn write(app: &mut SolveApp, form: &mut Form) {
    let Some(plan) = form.plan.take() else { return };
    // As `run` sets it.
    app.session.set_validation(app.preferences.validation);
    let given = tabs(app);
    if !plan.is_current(&app.session, &given) {
        preview(app, form, form.request.clone(), Some("ui.write_values.stale"));
        return;
    }
    let mut params = form.request.clone();
    params["preview"] = form.reply["preview"].clone();
    app.session.offer_link_values(Some(plan), given);
    let written = app.run(COMMAND, params);
    app.session.withdraw_link_values();
    let edits = app.session.take_link_value_edits();
    form.error = None;
    match written {
        Ok(mut reply) => {
            for edit in edits {
                let busy = app.docs.background_slots().find(|slot| slot.session.uid == edit.uid()).is_some_and(|slot| busy(app, slot));
                let tab = app.docs.background_slot_mut(edit.uid()).map(|slot| (&mut slot.session, busy));
                solidcraft_engine::adopt_link_values(edit, tab, &mut reply);
            }
            form.take(reply, None);
        }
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
    let mut picked = None;
    let (closed, action) = window.show(ctx, !running && !enter, |ui| {
        ui_kit::text(ui, tr!("ui.write_values.warning"), ui_kit::Text::Note("write_values_warning"));
        if form.files().iter().any(|row| row["tab"] == true) {
            ui_kit::text(ui, tr!("ui.write_values.tab_warning"), ui_kit::Text::Note("write_values_tab_warning"));
        }
        if let Some(job) = &form.job {
            let file = job.progress.item().map(|(file, _, _)| std::format!(" {file}")).unwrap_or_default();
            ui_kit::text(ui, &std::format!("{}{file}", tr!("ui.write_values.working")), ui_kit::Text::Hint("write_values_working"));
        }
        ui.add_enabled_ui(!running, |ui| picked = rows(ui, &mut form));
        if let Some(error) = &form.error {
            ui_kit::text(ui, &shown(error), ui_kit::Text::Error("write_values_error"));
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
    } else if let Some((file, choice)) = picked {
        choose(app, &mut form, file, choice);
    }
    app.write_values = Some(form);
}

/// A side picked for `file` (`None`: leave it as it is), previewed at once.
fn choose(app: &mut SolveApp, form: &mut Form, file: String, choice: Option<Value>) {
    match choice {
        Some(choice) => {
            form.unticked.remove(&file);
            form.choices.insert(file, choice)
        }
        None => form.choices.remove(&file),
    };
    if settled(app) {
        let request = form.asked();
        preview(app, form, request, None);
    }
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
    let request = form.asked();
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

/// A row's state in words, or as the command gave it; a tab's in its own words.
fn state_text(state: &str, tab: bool) -> &str {
    match state {
        "ready" if tab => tr!("ui.write_values.ready_in_tab"),
        "ready" => tr!("ui.write_values.ready"),
        "changed_in_tab" => tr!("ui.write_values.changed_in_tab"),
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
    (!said.is_empty()).then(|| shown(&said.join(": ")))
}

/// A name as the window shows names: in the language's quotes.
fn quoted(name: &str) -> String {
    format("ui.write_values.name", &[("name", name)])
}

/// The command's own text as the window shows it: each pair of backticks around a name as the language's quotes.
fn shown(text: &str) -> String {
    let parts: Vec<&str> = text.split('`').collect();
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        // A part after an odd backtick is a name when another backtick closes it; a lone one stays as it is.
        match (i % 2 == 1, i + 1 < parts.len()) {
            (true, true) => out.push_str(&quoted(part)),
            (true, false) => {
                out.push('`');
                out.push_str(part);
            }
            (false, _) => out.push_str(part),
        }
    }
    out
}

/// A file as a row names it: its name.
fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map_or_else(|| path.to_owned(), |name| name.to_string_lossy().to_string())
}

/// A placement as a row names it: its component, and the file that holds it when that is not this design.
fn placement(p: &Value) -> String {
    let name = quoted(p["name"].as_str().unwrap_or_default());
    match p["in"].as_str() {
        Some(file) => format("ui.write_values.held_in", &[("component", &name), ("file", &quoted(&file_name(file)))]),
        None => name,
    }
}

/// Values as a row gives them: "“width” 100 mm, “depth” 3 mm".
fn values(values: &Value) -> String {
    let each = values.as_object().into_iter().flatten().map(|(name, value)| std::format!("{} {}", quoted(name), value.as_str().unwrap_or_default()));
    each.collect::<Vec<_>>().join(", ")
}

/// The placements of `side`, from the row's `placements`.
fn on_side<'a>(side: &'a Value, placements: &'a [Value]) -> impl Iterator<Item = &'a Value> + 'a {
    side["placements"].as_array().into_iter().flatten().filter_map(|k| placements.get(usize::try_from(k.as_u64()?).ok()?))
}

/// The choice of the side the placement `p` of the file at `path` is on, as the command takes it: `in` only for one held in a file.
fn choice(path: &str, p: &Value) -> Value {
    let mut choice = json!({"file": path, "component": p["component"]});
    if let Some(held) = p.get("in") {
        choice["in"] = held.clone();
    }
    choice
}

/// The side of `row` the user chose, by its place in the row's `sides`.
fn chosen_side(form: &Form, row: &Value) -> Option<usize> {
    let c = form.choices.get(row["path"].as_str()?)?;
    let placements = row["placements"].as_array().map_or(&[][..], Vec::as_slice);
    let sides = row["sides"].as_array()?;
    sides.iter().position(|side| on_side(side, placements).any(|p| p["component"] == c["component"] && p.get("in") == c.get("in")))
}

/// The placements the values a row writes come from: with no sides every placement that asks something, with a side chosen its
/// placements; none with sides and no choice, which show them, nor for a row that writes no value.
fn asked_by(row: &Value) -> Option<String> {
    let placements = row["placements"].as_array().map_or(&[][..], Vec::as_slice);
    let sides = row["sides"].as_array().map_or(&[][..], Vec::as_slice);
    if row["changes"].as_array().is_none_or(Vec::is_empty) {
        return None;
    }
    let who: Vec<String> = match row["chosen"].as_u64().and_then(|k| sides.get(usize::try_from(k).ok()?)) {
        Some(side) => on_side(side, placements).map(placement).collect(),
        None if sides.is_empty() => placements.iter().filter(|p| p["values"].as_object().is_some_and(|v| !v.is_empty())).map(placement).collect(),
        None => return None,
    };
    (!who.is_empty()).then(|| format("ui.write_values.asked_by", &[("placements", &who.join(", "))]))
}

/// The sides of a row whose placements ask for different values: "leave it as it is", then each side with what it asks and its
/// placements, the one chosen marked; then the placements a choice leaves asking for something else, and how to give them their own
/// part; once the write is done, only those. The side picked and the choice it makes.
fn sides(ui: &mut egui::Ui, form: &Form, i: usize, row: &Value) -> Option<(String, Option<Value>)> {
    let path = row["path"].as_str().unwrap_or_default();
    let placements = row["placements"].as_array().map_or(&[][..], Vec::as_slice);
    let sides = row["sides"].as_array().map_or(&[][..], Vec::as_slice);
    let mut picked = None;
    if !sides.is_empty() && !form.finished() {
        let chosen = chosen_side(form, row);
        let file = quoted(&file_name(path));
        if ui_kit::list_picker(
            ui,
            &std::format!("write_values:side:{i}:leave"),
            &format("ui.write_values.leave", &[("file", &file)]),
            !form.choices.contains_key(path),
        )
        .clicked()
        {
            picked = Some((path.to_owned(), None));
        }
        for (k, side) in sides.iter().enumerate() {
            let who: Vec<String> = on_side(side, placements).map(placement).collect();
            let label = format("ui.write_values.side", &[("values", &values(&side["values"])), ("placements", &who.join(", "))]);
            if ui_kit::list_picker(ui, &std::format!("write_values:side:{i}:{k}"), &label, chosen == Some(k)).clicked() {
                picked = on_side(side, placements).next().map(|p| (path.to_owned(), Some(choice(path, p))));
            }
        }
    }
    let still = row["still_differ"].as_array().map_or(&[][..], Vec::as_slice);
    for p in still {
        let asks = format("ui.write_values.still_asks", &[("placement", &placement(p)), ("values", &values(&p["values"]))]);
        ui_kit::text(ui, &asks, ui_kit::Text::Hint("write_values_still_asks"));
    }
    if !still.is_empty() {
        let who: Vec<String> = still.iter().map(placement).collect();
        let own = format("ui.write_values.own_values", &[("placements", &who.join(", ")), ("file", &quoted(&file_name(path)))]);
        ui_kit::text(ui, &own, ui_kit::Text::Hint("write_values_own_values"));
    }
    picked
}

/// One block per file, in the command's order (every file that links another before it): the command's state and reason, each
/// placement a file holds ("in `a.sc`"), each value old → new, the files whose record it takes in, a tick where a file can be chosen,
/// the sides where its placements ask for different values. Then each choice made for a file the preview shows no sides of, which
/// can be taken back. The side picked, and the choice it makes.
fn rows(ui: &mut egui::Ui, form: &mut Form) -> Option<(String, Option<Value>)> {
    let mut picked = None;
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
                false => state_text(row["state"].as_str().unwrap_or_default(), row["tab"] == true),
            };
            let label = std::format!("{name}: {state}");
            if choosable {
                let mut on = form.ticked.contains(&path);
                let tick = ui_kit::checkbox(ui, &label, &mut on);
                crate::scenario::publish_handle(&std::format!("write_values:file:{i}"), tick.rect.center());
                if tick.changed() && on {
                    form.unticked.remove(&path);
                    form.ticked.insert(path);
                } else if tick.changed() {
                    form.ticked.remove(&path);
                    form.unticked.insert(path);
                }
            } else {
                ui_kit::text(ui, &label, ui_kit::Text::NameCell(false));
            }
            if let Some(by) = asked_by(row) {
                ui_kit::text(ui, &by, ui_kit::Text::Hint("write_values_asked_by"));
            }
            for change in row["changes"].as_array().into_iter().flatten() {
                let [name, old, new] = ["name", "old", "new"].map(|key| change[key].as_str());
                let change = std::format!("{}: {} → {}", name.unwrap_or_default(), old.unwrap_or("–"), new.unwrap_or_default());
                ui_kit::text(ui, &change, ui_kit::Text::Value("write_values_change", false));
            }
            if !records.is_empty() {
                let files: Vec<String> = records.iter().filter_map(Value::as_str).map(|f| quoted(&file_name(f))).collect();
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
            picked = sides(ui, form, i, row).or(picked.take());
        });
    }
    let shown: BTreeSet<&str> =
        form.files().iter().filter(|r| r["sides"].as_array().is_some_and(|s| !s.is_empty())).filter_map(|r| r["path"].as_str()).collect();
    for (k, file) in form.choices.keys().filter(|file| !shown.contains(file.as_str())).enumerate() {
        let leave = format("ui.write_values.leave", &[("file", &quoted(&file_name(file)))]);
        if ui_kit::list_picker(ui, &std::format!("write_values:unshown:{k}"), &leave, false).clicked() {
            picked = Some((file.clone(), None));
        }
    }
    picked
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "write_link_values_dialog_tests.rs"]
mod tests;
