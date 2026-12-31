//! Update All Levels…: which designs below this one would be updated and saved, and why; then the
//! run, with its progress and Cancel; then what became of each. Both parts are
//! `assembly.update_all_levels` on the file worker ([`file_load::Kind::UpdateLevels`]), each on a
//! copy of the design made when it is asked for. The preview gives back its plan ([`Levels`]), and
//! the write is given that plan, once, and saves only what it planned. This design's own links are
//! updated afterwards as Update Links does, in its tab, unless the write was cancelled or refused.
//!
//! The window belongs to the design it was opened for, in its tab. [`tick`] follows it every
//! frame, drawn or not: a closed tab stops what runs, and quitting waits for a save under way.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Value, json};
use solidcraft_engine::cmd::{Levels, WindowRun};
use solidcraft_engine::doc::Document;

use crate::file_load::{Kind, Request, begin_request};
use crate::{SolveApp, ui_kit};

/// The window, and what it runs.
pub struct Form {
    tab: u64,
    /// The design it was opened for ([`solidcraft_engine::Session::uid`]).
    uid: u64,
    /// This design when the preview was asked for.
    doc: Arc<Document>,
    component: Option<u64>,
    state: State,
    /// Closed while this design's own update was still to end.
    closed: bool,
    /// The rows opened to their components and warnings.
    open: BTreeSet<usize>,
    /// The browser, which can't save files beside the open one.
    web: bool,
    /// When what it shows now was first drawn.
    drawn: Option<f64>,
    /// Its first button works: what it shows has been there for [`SEEN_AFTER`], and the mouse
    /// was up since. That button comes up where Cancel was.
    armed: bool,
    /// Quit once the write has stopped.
    quit: bool,
}

/// Seconds.
const SEEN_AFTER: f64 = 0.5;

enum State {
    /// The worker's request `serial`; `write`: it saves.
    Working {
        serial: u64,
        write: bool,
    },
    Preview {
        reply: Value,
        levels: Box<Levels>,
    },
    Done {
        reply: Value,
        own: Own,
    },
    Failed(String),
}

/// This design's own update, after the write.
enum Own {
    /// It starts once its tab is shown, no sketch is open there and no other file work runs.
    Due,
    Running(u64),
    Updated,
    /// It was not made, and why.
    Not(String),
}

/// Open the window for every link of the design shown, or `component`'s, and start the preview.
pub(crate) fn open(app: &mut SolveApp, component: Option<u64>) {
    open_on(app, component, cfg!(target_arch = "wasm32"));
}

fn open_on(app: &mut SolveApp, component: Option<u64>, web: bool) {
    if let Some(form) = &app.update_levels {
        if saves(form) || own_due(form) {
            app.set_status(tr!("ui.update_levels.busy"), true);
            return;
        }
        close(app);
    }
    app.tree.links.ask_again();
    let (tab, uid, doc) = (app.docs.current_tab(), app.session.uid, app.session.doc.clone());
    let state = State::Failed(String::new());
    let form = Form { tab, uid, doc, component, state, closed: false, open: BTreeSet::new(), web, drawn: None, armed: false, quit: false };
    start(app, form, None);
}

fn saves(form: &Form) -> bool {
    matches!(form.state, State::Working { write: true, .. })
}

fn own_due(form: &Form) -> bool {
    matches!(form.state, State::Done { own: Own::Due | Own::Running(_), .. })
}

/// A write is waiting or running.
pub(crate) fn saving(app: &SolveApp) -> bool {
    app.update_levels.as_ref().is_some_and(saves)
}

/// The links of the design shown are to be updated once the designs below it are saved.
pub(crate) fn will_update(app: &SolveApp) -> bool {
    app.update_levels.as_ref().is_some_and(|form| (saves(form) || own_due(form)) && form.tab == app.docs.current_tab())
}

/// Its progress is drawn in its window now, so the card over the design is not.
pub(crate) fn shows_progress(app: &SolveApp) -> bool {
    !app.home.open
        && !crate::view_windows::is_clean(app)
        && app.update_levels.as_ref().is_some_and(|form| shown(app, form) && matches!(form.state, State::Working { .. }))
}

fn shown(app: &SolveApp, form: &Form) -> bool {
    !form.closed && form.tab == app.docs.current_tab() && form.uid == app.session.uid
}

/// Start the preview, or the write of the preview `plan`, for the design shown.
fn start(app: &mut SolveApp, mut form: Form, plan: Option<Box<Levels>>) {
    let write = plan.is_some();
    form.open.clear();
    (form.drawn, form.armed) = (None, false);
    form.state = if form.web {
        State::Failed(tr!("ui.update_levels.desktop").into())
    } else {
        let mut request = Request::new("", Kind::UpdateLevels);
        request.options.insert("dry_run".into(), json!(!write));
        if let Some(component) = form.component {
            request.options.insert("component".into(), json!(component));
        }
        if !write {
            form.doc = app.session.doc.clone();
        }
        let mut copy = app.session.scratch();
        copy.path.clone_from(&app.session.path);
        copy.levels = Some(WindowRun(plan));
        request.copy = Some(Box::new(copy));
        let serial = request.serial;
        begin_request(app, request).map_or_else(State::Failed, |()| State::Working { serial, write })
    };
    app.update_levels = Some(form);
}

/// Close the window. What it runs is stopped before the next file, and a write keeps the window
/// until it has said what it saved.
fn close(app: &mut SolveApp) {
    let Some(form) = &mut app.update_levels else { return };
    if let State::Working { serial, write } = form.state {
        app.file_load.cancel_serial(serial);
        if write && app.file_load.pending(serial) {
            return;
        }
    } else if own_due(form) {
        form.closed = true;
        return;
    }
    app.update_levels = None;
}

/// The worker's request `serial` ended: its reply, and the plan a preview made.
pub(crate) fn landed(app: &mut SolveApp, serial: u64, job: Result<(Value, Option<Box<Levels>>), String>, cancelled: bool) {
    let Some(form) = app.update_levels.as_mut() else { return };
    let State::Working { serial: asked, write } = form.state else { return };
    if asked != serial {
        return;
    }
    (form.drawn, form.armed) = (None, false);
    form.state = match job {
        Ok((reply, _)) if write => {
            let cancelled = cancelled || reply["cancelled"] == true;
            let own = if cancelled { Own::Not(tr!("operations.stopped").into()) } else { Own::Due };
            State::Done { reply, own }
        }
        Ok((reply, Some(levels))) if !cancelled => State::Preview { reply, levels },
        // Stopped before it saved a file: a write that saved one always replies.
        _ if cancelled => return gone(app),
        Ok(_) => State::Failed(String::new()),
        Err(error) => State::Failed(error),
    };
    say(app);
}

/// Update Links' request `serial` updated the design shown, as `reply` says.
pub(crate) fn own_updated(app: &mut SolveApp, serial: u64, reply: &Value) {
    if !app.update_levels.as_ref().is_some_and(|f| matches!(f.state, State::Done { own: Own::Running(asked), .. } if asked == serial)) {
        return;
    }
    let failed = list(&reply["failed"]).map(|f| format!("{}: {}", text(&f["name"]), crate::i18n::tr_diagnostic(text(&f["error"]))));
    let failed = failed.collect::<Vec<_>>().join("; ");
    own_ended(app, if failed.is_empty() { Own::Updated } else { Own::Not(failed) });
}

/// The summary of a write, on the status line.
fn say(app: &mut SolveApp) {
    let Some(Form { state: State::Done { reply, own }, .. }) = &app.update_levels else { return };
    let failed = matches!(own, Own::Not(_)) && reply["cancelled"] != true;
    app.set_localized_status(format!("{} · {}", summary(reply), own_text(own)), failed);
}

/// What it ran stopped with nothing to say.
fn gone(app: &mut SolveApp) {
    if app.update_levels.take().is_some_and(|form| form.quit) {
        crate::documents::request_quit(app);
    }
}

/// The app is to quit: a write is stopped first, and then it quits, asking about unsaved designs
/// as they are by then. Whether there is one.
pub(crate) fn quits_later(app: &mut SolveApp) -> bool {
    app.update_levels.as_mut().filter(|form| saves(form)).map(|form| form.quit = true).is_some()
}

/// Follow what runs, and whose it is.
pub(crate) fn tick(app: &mut SolveApp, ctx: &egui::Context) {
    let Some(form) = &app.update_levels else { return };
    let (tab, uid) = (form.tab, form.uid);
    let (there, quit) = (crate::documents::tab_for_uid(app, uid) == Some(tab), form.quit);
    match &form.state {
        State::Working { serial, write } => {
            let (serial, write) = (*serial, *write);
            if !there || write && (quit || app.quit_requested) {
                app.file_load.cancel_serial(serial);
            }
            // Taken off the queue before it began.
            if !app.file_load.pending(serial) {
                gone(app);
            }
            // Its reply is awaited whether or not anything else asks for a frame.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        _ if quit => gone(app),
        State::Done { own: Own::Due, .. } if !there => own_ended(app, Own::Not(tr!("ui.update_levels.own_changed").into())),
        State::Done { own: Own::Due, .. }
            if app.docs.current_tab() == tab && app.session.active_sketch.is_none() && crate::file_load::phase(app).is_none() =>
        {
            own_start(app);
        }
        State::Done { own: Own::Running(serial), .. } if !app.file_load.pending(*serial) => {
            // Refused, the status line says why; else it was cancelled.
            let why = app.status.as_ref().filter(|(_, _, error)| *error).map_or_else(|| tr!("operations.stopped").into(), |status| status.0.clone());
            own_ended(app, Own::Not(why));
        }
        State::Done { own: Own::Due | Own::Running(_), .. } => {}
        _ if !there || form.closed => app.update_levels = None,
        _ => {}
    }
}

fn own_ended(app: &mut SolveApp, ended: Own) {
    if let Some(Form { state: State::Done { own, .. }, .. }) = &mut app.update_levels {
        *own = ended;
    }
    say(app);
}

/// Update the links of this design, whose tab is shown, unless they are other links now.
fn own_start(app: &mut SolveApp) {
    let Some(form) = &app.update_levels else { return };
    if form.doc.links != app.session.doc.links {
        own_ended(app, Own::Not(tr!("ui.update_levels.own_changed").into()));
        return;
    }
    let mut request = Request::new("", Kind::UpdateLinks);
    if let Some(component) = form.component {
        request.options.insert("components".into(), json!([component]));
    }
    let serial = request.serial;
    let own = begin_request(app, request).map_or_else(Own::Not, |()| Own::Running(serial));
    own_ended(app, own);
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

const STATUSES: [(&str, &str); 7] = [
    ("planned", "ui.update_levels.planned"),
    ("saved", "ui.update_levels.saved"),
    ("unchanged", "ui.update_levels.unchanged"),
    ("held_back", "ui.update_levels.held_back"),
    ("left_out", "ui.update_levels.left_out"),
    ("failed", "operations.failed"),
    ("cancelled", "operations.stopped"),
];

fn status(step: &Value) -> &'static str {
    STATUSES.iter().find(|(status, _)| step["status"] == *status).map_or("", |(_, id)| id)
}

/// How many designs came to each status.
fn summary(reply: &Value) -> String {
    let count = |id: &str| list(&reply["steps"]).filter(|step| status(step) == id).count();
    let counts = STATUSES.iter().map(|(_, id)| (solidcraft_ui_text::tr_by_id(id), count(id))).filter(|(_, n)| *n > 0);
    counts.map(|(status, n)| format!("{status}: {n}")).collect::<Vec<_>>().join(", ")
}

fn own_text(own: &Own) -> String {
    match own {
        Own::Due | Own::Running(_) => tr!("file_load.updating_links").into(),
        Own::Updated => tr!("ui.command_done", command = tr!("cmd.component_update_links")),
        Own::Not(why) => tr!("ui.update_levels.own_not", why = why),
    }
}

/// The window, while its design is shown.
pub fn show(app: &mut SolveApp, ctx: &egui::Context) {
    let Some(mut form) = app.update_levels.take() else { return };
    if !shown(app, &form) {
        app.update_levels = Some(form);
        return;
    }
    let planned = matches!(&form.state, State::Preview { reply, .. } if list(&reply["steps"]).any(|step| step["status"] == "planned"));
    let (ok, cancel) = match &form.state {
        State::Working { .. } => ("", "ui.cancel"),
        State::Preview { .. } if planned => ("ui.update_levels.save", "ui.cancel"),
        State::Failed(_) if !form.web => ("ui.update_levels.again", "ui.close"),
        _ => ("", "ui.close"),
    };
    // This design's own links whose file changed, is gone or was not looked at, as the Browser
    // marks them: no design below has to be saved for them, and they are not up to date.
    let parts = app.session.doc.components.iter().filter(|part| form.component.is_none_or(|only| only == part.id));
    let notes = parts.filter_map(|part| Some(format!("{}: {}", part.name, solidcraft_ui_text::tr_by_id(app.tree.links.get(part.id)?.note?))));
    let notes = notes.collect::<Vec<_>>().join("\n");
    let (now, up, armed) = (ctx.input(|i| i.time), !ctx.input(|i| i.pointer.any_down()), form.armed);
    form.armed |= up && now - *form.drawn.get_or_insert(now) >= SEEN_AFTER;
    if !armed {
        ctx.request_repaint_after(std::time::Duration::from_millis(50));
    }
    let (Form { state, open, .. }, label) = (&mut form, |id: &'static str| if id.is_empty() { "" } else { solidcraft_ui_text::tr_by_id(id) });
    let say = |ui: &mut egui::Ui, key: &str, text: &str| {
        ui_kit::text(ui, text, ui_kit::Text::Report(key, false));
    };
    let (closed, action) = ui_kit::Window::new(egui::Id::unique("sc_update_levels"), "update", tr!("cmd.assembly_update_all_levels"))
        .cards(3.0)
        // Saving takes a click: Enter is never Update and Save.
        .fields()
        .actions(label(ok), label(cancel), None)
        .show(ctx, armed, |ui| match state {
            State::Working { serial, write } => {
                let (item, stopping) = app.file_load.progress_of(*serial).unwrap_or_default();
                let line = match &item {
                    _ if stopping => tr!("file_load.stopping").to_string(),
                    Some((name, n, count)) if *write => {
                        tr!("ui.update_levels.progress", name = name, done = &(n + 1).to_string(), total = &count.to_string())
                    }
                    _ => tr!("ui.update_levels.checking").to_string(),
                };
                say(ui, "update_levels_progress", &line);
                ui_kit::progress(ui, "update_levels", item.map_or(0.0, |(_, n, count)| n as f32 / count.max(1) as f32));
            }
            State::Preview { reply, .. } => {
                let current = notes.is_empty() && list(&reply["steps"]).all(|step| step["status"] == "unchanged");
                let intro = match (planned, current) {
                    (true, _) => tr!("ui.update_levels.intro"),
                    (_, true) => tr!("ui.update_levels.up_to_date"),
                    _ => tr!("ui.update_levels.nothing"),
                };
                say(ui, "update_levels_intro", intro);
                if !planned && !notes.is_empty() {
                    say(ui, "update_levels_own", &notes);
                }
                rows(ui, reply, open);
            }
            State::Done { reply, own } => {
                say(ui, "update_levels_summary", &summary(reply));
                say(ui, "update_levels_own", &own_text(own));
                rows(ui, reply, open);
            }
            State::Failed(error) => {
                ui_kit::text(ui, &crate::i18n::tr_diagnostic(error), ui_kit::Text::Error("update_levels_error"));
            }
        });
    if action == ui_kit::Action::Ok {
        let plan = match std::mem::replace(&mut form.state, State::Failed(String::new())) {
            State::Preview { levels, .. } => Some(levels),
            _ => None,
        };
        start(app, form, plan);
        return;
    }
    app.update_levels = Some(form);
    if closed || action == ui_kit::Action::Cancel {
        close(app);
    }
}

/// Each design: where it is used, what became of it and why; opened, its updated components and
/// its warnings. Then the warnings of the whole run.
fn rows(ui: &mut egui::Ui, reply: &Value, open: &mut BTreeSet<usize>) {
    let columns = [
        ui_kit::Column::new(tr!("ui.design"), 1.4),
        ui_kit::Column::new(tr!("ui.weld.section.where"), 1.6),
        ui_kit::Column::new(tr!("ui.sketch_report.status"), 1.5),
        ui_kit::Column::new(tr!("ui.panel_layout.details"), 3.0).flex(),
    ];
    if list(&reply["steps"]).next().is_some() {
        ui_kit::table_custom(ui, "update_levels", &columns, "", |ui, table| {
            table.headers(ui, |_, _| false);
            for (n, step) in list(&reply["steps"]).enumerate() {
                let name = std::path::Path::new(text(&step["path"])).file_name().unwrap_or_default().to_string_lossy();
                let mut place = text(&step["chain"]).to_string();
                if step["others"].as_u64().is_some_and(|others| others > 0) {
                    place = format!("{place} {}", tr!("ui.update_levels.others", count = &step["others"].to_string()));
                }
                let updated = list(&step["updated"]).map(text).collect::<Vec<_>>().join(", ");
                let updated = (!updated.is_empty()).then(|| format!("{}: {updated}", tr!("cmd.component_update_links")));
                let more: Vec<String> =
                    updated.into_iter().chain(list(&step["warnings"]).map(|w| crate::i18n::tr_diagnostic(text(w)).to_string())).collect();
                let why = crate::i18n::tr_diagnostic(text(&step["why"]));
                table.row(ui, &format!("update_levels:{n}"), false, |row| {
                    row.cell(|ui| {
                        if !more.is_empty() {
                            let side = solidcraft_theme::Tokens::get().space_16;
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
                            if ui_kit::disclosure_button_at(ui, rect, open.contains(&n), &name).clicked() && !open.remove(&n) {
                                open.insert(n);
                            }
                        }
                        ui_kit::text(ui, &name, ui_kit::Text::NameCell(false));
                    });
                    for shown in [place.as_str(), solidcraft_ui_text::tr_by_id(status(step)), &why] {
                        row.cell(|ui| ui_kit::text(ui, shown, ui_kit::Text::Cell));
                    }
                });
                if open.contains(&n) {
                    ui.indent(n, |ui| ui_kit::text(ui, &more.join("\n"), ui_kit::Text::Note(&format!("update_levels_more:{n}"))));
                }
            }
        });
    }
    for (i, warning) in list(&reply["warnings"]).enumerate() {
        ui_kit::text(ui, &crate::i18n::tr_diagnostic(text(warning)), ui_kit::Text::Note(&format!("update_levels_warning:{i}")));
    }
}

#[cfg(test)]
#[path = "update_levels_dialog_tests.rs"]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests;
