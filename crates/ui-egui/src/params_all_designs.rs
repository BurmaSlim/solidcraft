//! The All Designs page: every parameter of every design in the tree, read by `parameters.all_designs` on a copy beside the window,
//! once per state of the design. The rows are dimmed and take nothing while the reply kept is not the design's as it is now. A value
//! defined in this design is edited as on the Named page; the "…" menu opens or shows a row's design and sets what this design's own
//! links keep.
use super::*;
use serde::Deserialize;
use solidcraft_engine::doc::progress::Progress;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, TryRecvError};

/// What a reply was read for: the design, its state and its file, which its links are found from.
type Key = (String, u64, Option<String>);

#[derive(Default)]
pub(super) struct State {
    reply: Option<(Key, Arc<Listing>)>,
    job: Option<Job>,
    /// Why the last read gave no reply, for the state it was asked for: none is asked for that state again until Read Again.
    stopped: Option<(Key, String)>,
    passed_only: bool,
    /// An edit or a link's change was sent since the reply came in: its rows take nothing more until it is read again.
    sent: bool,
    /// A design to open once the dialog is back with its tab.
    open: Option<String>,
    /// Reads started, for the tests.
    pub reads: u32,
}

impl State {
    /// Stop the read under way, as the page is left.
    pub(super) fn stop(&mut self) {
        self.job = None;
    }
    pub(super) fn take_open(&mut self) -> Option<String> {
        self.open.take()
    }
}

/// The grid's section: a name no feature's group holds.
const SALT: &str = "\u{1}all_designs";

/// A read running beside the window; dropped, it stops.
struct Job {
    key: Key,
    done: Receiver<Result<Listing, String>>,
    progress: Arc<Progress>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.progress.cancel();
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Reply {
    files: Vec<Option<String>>,
    placements: Vec<Place>,
    rows: Vec<Line>,
    truncated: bool,
    why: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Place {
    parent: Option<usize>,
    component: Option<u64>,
    name: Option<String>,
    file: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Line {
    name: Option<String>,
    display_value: Option<f64>,
    unit: String,
    expression: String,
    state: String,
    why: Option<String>,
    defined_in: usize,
    set_by: Option<At>,
    passed_to: Vec<usize>,
    kept_own_in: Vec<At>,
    used_by: Vec<Used>,
}

/// A placement, with the expression its link sets a value by, or why it keeps its own.
#[derive(Deserialize, Default)]
#[serde(default)]
struct At {
    placement: usize,
    expression: String,
    why: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Used {
    file: usize,
    features: usize,
}

/// A reply, with the name each placement is shown by: short, and told apart from a sibling's of the same name by its component.
struct Listing {
    reply: Reply,
    names: Vec<String>,
}

const NAME: usize = 0;
const EXPR: usize = 1;
const VALUE: usize = 2;
const DEFINED: usize = 3;
const PASSED: usize = 4;
const KEPT: usize = 5;
const USED: usize = 6;
const STATE: usize = 7;
const MENU: usize = 8;

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// At most 64 characters of `text`: a cell shows no more, and what is drawn stays small whatever a design holds.
fn short(text: &str) -> Cow<'_, str> {
    match text.char_indices().nth(64) {
        Some((at, _)) => Cow::Owned(std::format!("{}…", &text[..at])),
        None => Cow::Borrowed(text),
    }
}

/// The first three of `items`, then how many more.
fn some(items: impl ExactSizeIterator<Item = String>) -> String {
    let more = items.len().saturating_sub(3);
    let mut shown: Vec<String> = items.take(3).collect();
    if more > 0 {
        shown.push(tr!("parameters.all.more", count = &more.to_string()));
    }
    shown.join(", ")
}

impl Listing {
    fn of(reply: Reply) -> Listing {
        let mut names: Vec<String> = reply
            .placements
            .iter()
            .enumerate()
            .map(|(at, place)| match (&place.name, at) {
                (Some(name), _) => short(name).into_owned(),
                (None, 0) => reply
                    .files
                    .first()
                    .cloned()
                    .flatten()
                    .map_or_else(|| tr!("parameters.all.this_design").to_owned(), |f| short(file_name(&f).trim_end_matches(".sc")).into_owned()),
                (None, _) => "?".to_owned(),
            })
            .collect();
        // Siblings shown alike are told apart by their components, which differ, at the front of every label in their group: no name can
        // read like another's, and a menu that cuts a long label short keeps it.
        let mut seen: BTreeMap<(Option<usize>, &str), usize> = BTreeMap::new();
        for (place, name) in reply.placements.iter().zip(&names) {
            *seen.entry((place.parent, name.as_str())).or_default() += 1;
        }
        let alike: BTreeSet<Option<usize>> = seen.iter().filter(|(_, n)| **n > 1).map(|((parent, _), _)| *parent).collect();
        for (name, place) in names.iter_mut().zip(&reply.placements) {
            if alike.contains(&place.parent) && place.parent.is_some() {
                *name = std::format!("#{} {name}", place.component.unwrap_or_default());
            }
        }
        Listing { reply, names }
    }

    /// The chain of placement `at` from this design, such as `range_box / main_box / door`; a parent comes before its children.
    fn chain(&self, at: usize) -> String {
        let mut names = Vec::new();
        let mut next = Some(at);
        while let Some(p) = next {
            names.push(self.names.get(p).map_or("?", String::as_str));
            next = self.reply.placements.get(p).and_then(|place| place.parent).filter(|parent| *parent < p);
        }
        names.reverse();
        // A deep chain keeps its top two names, which say which of this design's links it is in, and its last ones.
        if names.len() > 32 {
            names.splice(2..names.len() - 29, ["…"]);
        }
        names.join(" / ")
    }

    /// What the cell of row `r` in column `col` says, past the name, the expression and the value.
    fn cell(&self, r: &Line, col: usize) -> String {
        match col {
            DEFINED => self.chain(r.defined_in),
            PASSED => {
                let passed = some(r.passed_to.iter().map(|p| self.chain(*p)));
                let set = r.set_by.as_ref().map(|set| tr!("parameters.all.set_by", expression = &short(&set.expression)));
                set.into_iter().chain((!passed.is_empty()).then_some(passed)).collect::<Vec<_>>().join(", ")
            }
            KEPT => some(r.kept_own_in.iter().map(|k| std::format!("{} ({})", self.chain(k.placement), short(&k.why)))),
            USED => some(r.used_by.iter().map(|u| {
                let file = self.reply.files.get(u.file).cloned().flatten().unwrap_or_default();
                tr!("parameters.all.features_in", count = &u.features.to_string(), file = &short(file_name(&file)))
            })),
            STATE => state_text(r),
            _ => String::new(),
        }
    }

    /// The placement at the top level of this design that holds `at`, with its component.
    fn top(&self, at: usize) -> Option<(usize, u64)> {
        let mut at = at;
        for _ in 0..self.reply.placements.len() {
            let place = self.reply.placements.get(at)?;
            match place.parent {
                Some(0) => return place.component.map(|c| (at, c)),
                Some(p) if p < at => at = p,
                _ => return None,
            }
        }
        None
    }
}

fn state_text(r: &Line) -> String {
    let words = match r.state.as_str() {
        "current" => return String::new(),
        "changed_since_read" => tr!("parameters.all.changed_since_read"),
        "missing" => tr!("parameters.all.missing"),
        "unreadable" => tr!("parameters.all.unreadable"),
        "loop" => tr!("parameters.all.loop"),
        "too_deep" => tr!("parameters.all.too_deep"),
        "not_worked_out" => tr!("parameters.all.not_worked_out"),
        _ => tr!("parameters.all.truncated"),
    };
    r.why.as_ref().map_or_else(|| words.to_owned(), |why| std::format!("{words}: {}", short(why)))
}

fn key(app: &SolveApp) -> Key {
    (app.session.document_id.clone(), app.session.model_revision(), app.session.path.clone())
}

/// Whether the reply kept is the design's as it is now, with no read under way and nothing sent or still to land since: only then do
/// its rows take edits and actions.
fn fresh(app: &SolveApp, d: &ParamsDialog) -> bool {
    d.all.job.is_none() && d.all.stopped.is_none() && !d.all.sent && !pending(app) && d.all.reply.as_ref().is_some_and(|(k, _)| *k == key(app))
}

/// Whether a change of this design is computing or queued, worked out without asking the disk anything.
fn pending(app: &SolveApp) -> bool {
    app.deferred.is_some() || !app.deferred_queue.is_empty() || app.applying.is_some()
}

fn browser_build() -> bool {
    #[cfg(test)]
    if tests::BROWSER.get() {
        return true;
    }
    cfg!(target_arch = "wasm32")
}

/// Read the design's tree beside the window, for the design as it is now.
fn read(app: &SolveApp, d: &mut ParamsDialog) {
    d.all.job = None;
    d.all.stopped = None;
    d.all.sent = false;
    let key = key(app);
    let copy = app.session.scratch();
    let progress = Arc::new(Progress::default());
    let (tx, done) = std::sync::mpsc::channel();
    let watched = progress.clone();
    #[cfg(test)]
    let gate = tests::GATE.take();
    let work = move || {
        #[cfg(test)]
        if gate.is_some_and(|gate| gate.recv().is_err()) {
            return;
        }
        let mut copy = copy;
        let read = solidcraft_engine::doc::progress::watch(watched, || copy.execute("parameters.all_designs", &json!({})));
        // The shown names are worked out here too, not on the window thread.
        let _ = tx.send(read.map_err(|e| e.to_string()).and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string())).map(Listing::of));
    };
    d.all.reads += 1;
    #[cfg(not(target_arch = "wasm32"))]
    if let Err(e) = solidcraft_kernel::kernel_thread("all-designs").spawn(work) {
        d.all.stopped = Some((key, e.to_string()));
        return;
    }
    #[cfg(target_arch = "wasm32")]
    drop(work);
    d.all.job = Some(Job { key, done, progress });
}

/// Take in a finished read; drop one for another state of the design, and read for this one when none is kept.
fn follow(app: &SolveApp, d: &mut ParamsDialog) {
    if browser_build() {
        return;
    }
    let now = key(app);
    if d.all.job.as_ref().is_some_and(|job| job.key != now) {
        d.all.job = None;
    }
    if let Some(job) = &d.all.job {
        let read = match job.done.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(tr!("parameters.all.stopped").to_owned()),
            Ok(read) => read,
        };
        let job_key = job.key.clone();
        d.all.job = None;
        match read {
            Ok(listing) => d.all.reply = Some((job_key, Arc::new(listing))),
            Err(why) => d.all.stopped = Some((job_key, why)),
        }
    }
    let kept = d.all.reply.as_ref().is_some_and(|(k, _)| *k == now);
    let stopped = d.all.stopped.as_ref().is_some_and(|(k, _)| *k == now);
    if (!kept || d.all.sent) && !stopped && d.all.job.is_none() && !pending(app) {
        read(app, d);
    }
}

/// The lines above the table: what is being read, why nothing is, and the page's own controls.
pub(super) fn toolbar(app: &mut SolveApp, ui: &mut egui::Ui, d: &mut ParamsDialog) {
    follow(app, d);
    if browser_build() {
        ui_kit::text(ui, tr!("parameters.all.desktop_only"), ui_kit::Text::Hint("all_designs_desktop"));
        return;
    }
    ui.horizontal(|ui| {
        let passed = ui_kit::checkbox(ui, tr!("parameters.all.passed_only"), &mut d.all.passed_only);
        crate::scenario::publish_target("params:all:passed_only", passed.rect);
        let again = ui_kit::button(ui, tr!("parameters.all.read_again"), ui_kit::Button::Normal);
        crate::scenario::publish_target("params:all:read_again", again.rect);
        if again.clicked() {
            read(app, d);
        }
    });
    if let Some(job) = &d.all.job {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
        let file = job.progress.item().map(|(file, _, _)| std::format!(" {file}")).unwrap_or_default();
        ui.horizontal(|ui| {
            ui_kit::text(ui, &std::format!("{}{file}", tr!("parameters.all.reading")), ui_kit::Text::Hint("all_designs_reading"));
            let cancel = ui_kit::button(ui, solidcraft_ui_text::tr_label("Cancel"), ui_kit::Button::Normal);
            crate::scenario::publish_target("params:all:cancel", cancel.rect);
            if cancel.clicked() {
                let cancelled = d.all.job.take().map(|job| job.key.clone());
                d.all.stopped = cancelled.map(|key| (key, tr!("parameters.all.stopped").to_owned()));
            }
        });
    }
    if let Some((_, why)) = &d.all.stopped {
        ui_kit::text(ui, why, ui_kit::Text::Error("all_designs_stopped"));
    }
    if let Some((_, listing)) = &d.all.reply
        && let Some(why) = listing.reply.why.as_deref().filter(|_| listing.reply.truncated)
    {
        ui_kit::text(ui, why, ui_kit::Text::Note("all_designs_truncated"));
    }
}

/// The rows the filter and Show only passed values leave; a placement that can't be read is never left out.
fn visible(listing: &Listing, filter: &str, passed_only: bool) -> Vec<usize> {
    let filter = filter.to_lowercase();
    (0..listing.reply.rows.len())
        .filter(|i| {
            let Some(r) = listing.reply.rows.get(*i) else { return false };
            let Some(name) = &r.name else { return true };
            (!passed_only || !r.passed_to.is_empty() || r.set_by.is_some())
                && (filter.is_empty() || name.to_lowercase().contains(&filter) || solidcraft_engine::doc::name_words_match(name, &filter))
        })
        .collect()
}

/// The page's table, dimmed and taking nothing while the reply is not the design's as it is now.
pub(super) fn table(app: &mut SolveApp, ui: &mut egui::Ui, d: &mut ParamsDialog, named: &[Row]) {
    let Some((_, listing)) = d.all.reply.clone() else { return };
    let fresh = fresh(app, d);
    let rows = visible(&listing, &d.filter, d.all.passed_only);
    crate::scenario::publish_count("params:all:count", rows.len() as f64);
    let editable: BTreeMap<&str, &Row> = named.iter().filter(|r| r.source == "user" && !r.read_only).map(|r| (r.name.as_str(), r)).collect();
    use ui_kit::{CellKind, GridColumn};
    let column = |id, title: &str| GridColumn::new(id, title, 1.0, CellKind::ReadOnly).flex();
    let columns = vec![
        GridColumn::new("name", "Name", 1.5, CellKind::ReadOnly).flex(),
        GridColumn::new("expression", "Expression", 1.5, CellKind::Expression).flex().edit_on_click(),
        GridColumn::new("value", "Value", 1.0, CellKind::ReadOnly).flex(),
        column("defined_in", tr!("parameters.all.defined_in")),
        column("passed_to", tr!("parameters.all.passed_to")),
        column("kept_own_in", tr!("parameters.all.kept_own_in")),
        column("used_by", tr!("parameters.redesign.used_by")),
        column("state", tr!("parameters.all.state")),
        GridColumn::new("actions", "Actions", 0.0, CellKind::Custom).icon_only().min_content_width(ui_kit::table_row_height()),
    ];
    let widths = columns_id().with("all_designs");
    let manual: Vec<Option<f32>> = ui.ctx().data_mut(|m| m.get_persisted(widths)).unwrap_or_default();
    let layout: Vec<_> = columns.iter().enumerate().map(|(i, c)| c.layout(manual.get(i).copied().flatten())).collect();
    let state = grid_state(d, SALT);
    if !d.grids.iter().any(|g| g == SALT) {
        d.grids.push(SALT.to_owned());
    }
    let out = ui.add_enabled_ui(fresh, |ui| {
        ui_kit::table_custom(ui, "all_designs", &layout, tr!("manage.empty"), |ui, table| {
            table.headers_resizable(ui, widths, |_, _| false);
            let mut grid = Grid { app, d, listing: &listing, rows: &rows, editable: &editable, columns: &columns, fresh };
            ui_kit::Grid::new("all_designs").state(state).show_in(ui, table, &mut grid, |_, _, _| {})
        })
    });
    if fresh {
        edit(app, ui.ctx(), d, &listing, &rows, &editable, out.inner);
    }
}

/// The grid's edits, in the Named page's columns, applied as the Named page applies them: only on a row defined in this design.
fn edit(
    app: &mut SolveApp,
    ctx: &egui::Context,
    d: &mut ParamsDialog,
    listing: &Listing,
    rows: &[usize],
    editable: &BTreeMap<&str, &Row>,
    mut out: ui_kit::GridOutput,
) {
    let ours = |key: &str| editable.contains_key(key) && rows.iter().any(|i| own(listing, *i).is_some_and(|name| name == key));
    out.edits.retain(|e| e.col() == EXPR && matches!(e.row(), ui_kit::RowRef::Existing(name) if ours(name)));
    for e in &mut out.edits {
        let (ui_kit::Edit::Set { col, .. } | ui_kit::Edit::Clear { col, .. }) = e;
        *col = EXPRESSION;
    }
    out.editing = out.editing.filter(|(name, col, _)| *col == EXPR && ours(name)).map(|(name, _, text)| (name, EXPRESSION, text));
    out.cancelled = out.cancelled.filter(|(name, col)| *col == EXPR && ours(name)).map(|(name, _)| (name, EXPRESSION));
    if !out.edits.is_empty() && app.preferences.parameters_apply_live {
        d.all.sent = true;
    }
    let named: Vec<&Row> = editable.values().copied().collect();
    apply_grid(app, ctx, d, &named, SALT, out);
}

/// The name of row `i` when it is defined in this design and set by no link: the one kind of row edited here.
fn own(listing: &Listing, i: usize) -> Option<&str> {
    let r = listing.reply.rows.get(i)?;
    (r.defined_in == 0 && r.set_by.is_none()).then_some(r.name.as_deref()).flatten()
}

struct Grid<'a> {
    app: &'a mut SolveApp,
    d: &'a mut ParamsDialog,
    listing: &'a Listing,
    rows: &'a [usize],
    editable: &'a BTreeMap<&'a str, &'a Row>,
    columns: &'a [ui_kit::GridColumn],
    fresh: bool,
}

impl Grid<'_> {
    fn line(&self, row: usize) -> Option<(usize, &Line)> {
        let i = *self.rows.get(row)?;
        Some((i, self.listing.reply.rows.get(i)?))
    }
    fn editable(&self, row: usize) -> Option<&Row> {
        let (i, _) = self.line(row)?;
        own(self.listing, i).and_then(|name| self.editable.get(name).copied())
    }
}

/// Where a row that is not edited here is changed.
fn where_to_change(listing: &Listing, r: &Line) -> String {
    if let Some(set) = &r.set_by {
        return tr!("parameters.all.set_by_link", chain = &listing.chain(set.placement));
    }
    let place = listing.reply.placements.get(r.defined_in);
    let file = place.and_then(|p| listing.reply.files.get(p.file?)).cloned().flatten().unwrap_or_default();
    tr!("parameters.all.defined_elsewhere", file = file_name(&file))
}

impl ui_kit::GridSource for Grid<'_> {
    fn cell_ranges(&self) -> bool {
        false
    }
    fn columns(&self) -> Vec<ui_kit::GridColumn> {
        self.columns.to_vec()
    }
    fn row_count(&self) -> usize {
        self.rows.len()
    }
    fn row_key(&self, row: usize) -> std::borrow::Cow<'_, str> {
        match self.line(row) {
            Some((i, r)) => match own(self.listing, i) {
                Some(name) => Cow::Borrowed(name),
                None if r.name.is_none() => Cow::Owned(std::format!("!{i}")),
                None => Cow::Owned(std::format!("{}/{}", r.defined_in, r.name.as_deref().unwrap_or_default())),
            },
            None => Cow::Borrowed(""),
        }
    }
    fn text(&self, row: usize, col: usize) -> std::borrow::Cow<'_, str> {
        let Some((_, r)) = self.line(row) else { return Cow::Borrowed("") };
        match col {
            NAME => r.name.as_deref().map_or_else(|| Cow::Owned(self.listing.chain(r.defined_in)), short),
            EXPR => match self.editable(row) {
                // While typed in, the cell holds what it had before the typing, as on the Named page, so the edit is still a change.
                Some(n) => match &self.d.typing {
                    Some((salt, name, EXPRESSION, before)) if salt == SALT && *name == n.name => {
                        Cow::Borrowed(before.as_deref().unwrap_or(&n.expression))
                    }
                    _ => Cow::Borrowed(self.d.editing.get(&n.name).or_else(|| self.d.applying.get(&n.name)).unwrap_or(&n.expression)),
                },
                None => Cow::Borrowed(&r.expression),
            },
            VALUE => Cow::Owned(r.display_value.map_or_else(|| "—".to_owned(), |v| std::format!("{v:.4} {}", r.unit).trim_end().to_owned())),
            DEFINED..=STATE => Cow::Owned(self.listing.cell(r, col)),
            _ => Cow::Borrowed(""),
        }
    }
    fn kind(&self, row: usize, col: usize) -> Option<ui_kit::CellKind> {
        (col == EXPR && (!self.fresh || self.editable(row).is_none())).then_some(ui_kit::CellKind::ReadOnly)
    }
    fn set_cell(&mut self, row: usize, col: usize, text: &str) -> Result<(), String> {
        let Some(r) = self.editable(row).cloned().filter(|_| col == EXPR && self.fresh) else { return Err(String::new()) };
        // As on the Named page: an emptied number keeps its expression, and a live edit is checked before it is handed back.
        if (!is_text_param(&r) && text.trim().is_empty()) || !self.app.preferences.parameters_apply_live {
            return Ok(());
        }
        check_cached(self.app, self.d, text, &r.unit).map(|_| ())
    }
    fn draw(&mut self, ui: &mut egui::Ui, row: usize, col: usize) -> Option<egui::Response> {
        if col != MENU || !self.fresh {
            return None;
        }
        let (i, _) = self.line(row)?;
        let scope = egui::UiBuilder::new().scope_id(egui::Id::unique(("sc_all_designs_actions", self.d.opening, i)));
        Some(ui.scope_builder(scope, |ui| menu(self.app, ui, self.d, self.listing, self.editable, i)).inner)
    }
    fn drawn(&mut self, _ui: &egui::Ui, row: usize, col: usize, response: &egui::Response, _editing: bool) {
        let Some((_, r)) = self.line(row) else { return };
        if col == NAME
            && let Some(name) = &r.name
        {
            crate::scenario::publish_target(&std::format!("params:all:{}:{name}", r.defined_in), response.rect);
        }
        if col == EXPR {
            match self.editable(row) {
                Some(n) => crate::scenario::publish_target(&std::format!("params:all:expr:{}", n.name), response.rect),
                None if r.name.is_some() => _ = response.clone().backing_on_hover_text(where_to_change(self.listing, r)),
                None => {}
            }
        }
    }
}

/// A row's "…" menu: each item names what it acts on.
fn menu(app: &mut SolveApp, ui: &mut egui::Ui, d: &mut ParamsDialog, listing: &Listing, master: &BTreeMap<&str, &Row>, i: usize) -> egui::Response {
    let response = ui_kit::compact_button(ui, "…", tr!("parameters.redesign.actions"), true, false);
    let Some(r) = listing.reply.rows.get(i) else { return response };
    crate::scenario::publish_handle(&std::format!("params:all:menu:{i}"), response.rect.center());
    let places = &listing.reply.placements;
    let name = r.name.clone().unwrap_or_default();
    let label = |p: usize| listing.names.get(p).cloned().unwrap_or_default();
    let mut items = Vec::new();
    let file = places.get(r.defined_in).and_then(|p| listing.reply.files.get(p.file?)).cloned().flatten();
    if let Some(file) = file.as_deref().filter(|_| r.defined_in != 0) {
        items.push(ui_kit::Item::action("open", &tr!("parameters.all.open", file = file_name(file)), ""));
    }
    let top = listing.top(r.defined_in);
    if let Some((p, _)) = top {
        items.push(ui_kit::Item::action("show", &tr!("parameters.all.show", component = &label(p)), "select"));
    }
    let links = &app.session.doc.links;
    let mut keeps = Vec::new();
    for p in r.passed_to.iter().copied().filter(|p| r.name.is_some() && places.get(*p).is_some_and(|p| p.parent == Some(0))) {
        let Some(component) = places.get(p).and_then(|p| p.component) else { continue };
        if links.get(&component).is_some_and(|l| l.parameters_by_name && !l.parameters_kept.contains(&name)) {
            items.push(ui_kit::Item::action(&std::format!("keep:{}", keeps.len()), &tr!("parameters.all.keep", component = &label(p)), ""));
            keeps.push(component);
        }
    }
    // This design's own number parameter of the name and kind, which a link of its own can take.
    let kind = solidcraft_engine::doc::expr::Kind::from_unit;
    let master = master.get(name.as_str()).filter(|m| !is_text_param(m) && kind(&m.unit) == kind(&r.unit));
    let take = top.filter(|(p, _)| *p == r.defined_in && r.name.is_some() && master.is_some()).and_then(|(p, component)| {
        let link = links.get(&component)?;
        let kept = link.parameters_kept.contains(&name);
        let offered = if link.parameters_by_name { kept } else { !kept && link.parameter_expressions.get(&name).is_none_or(|e| e.trim() != name) };
        offered.then_some((p, component, link.parameters_by_name))
    });
    if let Some((p, ..)) = take {
        items.push(ui_kit::Item::action("take", &tr!("parameters.all.take", component = &label(p)), ""));
    }
    let picked = {
        let _names = solidcraft_ui_text::resolved_labels();
        ui_kit::Menu::button_items(&response, &items)
    };
    let Some(picked) = picked else { return response };
    let kept = |component: u64| links_kept(app, component);
    let ran = match picked.id.as_str() {
        "open" => {
            d.all.open = file;
            Ok(Value::Null)
        }
        "show" => {
            let path = top.map(|(_, c)| app.session.doc.first_path(c)).unwrap_or_default();
            if !path.is_empty() {
                let _ = app.run("select.set", json!({"items": [{"type": "occurrence", "path": &path}]}));
                crate::browser::reveal_occurrence(app, &path);
            }
            Ok(Value::Null)
        }
        "take" => match take {
            Some((_, component, true)) => {
                let keep: Vec<String> = kept(component).into_iter().filter(|k| *k != name).collect();
                app.run_heavy("component.link_parameters", json!({"component": component, "keep": keep}))
            }
            Some((_, component, false)) => app.run_heavy("component.link_parameters", json!({"component": component, "set": {&name: &name}})),
            None => Ok(Value::Null),
        },
        id => match id.strip_prefix("keep:").and_then(|k| k.parse::<usize>().ok()).and_then(|k| keeps.get(k)) {
            Some(component) => {
                let mut keep = kept(*component);
                keep.push(name.clone());
                app.run_heavy("component.link_parameters", json!({"component": component, "keep": keep}))
            }
            None => Ok(Value::Null),
        },
    };
    if picked.id.starts_with("keep:") || picked.id == "take" {
        d.all.sent = true;
    }
    d.error = ran.err();
    response
}

fn links_kept(app: &SolveApp, component: u64) -> Vec<String> {
    app.session.doc.links.get(&component).map(|l| l.parameters_kept.iter().cloned().collect()).unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "params_all_designs_tests.rs"]
mod tests;
