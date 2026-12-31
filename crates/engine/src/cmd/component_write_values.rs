//! Write Values to Design (`component.write_link_values`): the values this design passes to the design files it links directly, written
//! into those files, so that each opens on its own at the values this design gives it.
//!
//! [`prepare`] changes nothing. It reads, in two passes: first every fact about every file and every placement of it, with no early
//! return; then only the files that no fact stops are prepared in memory at the new values. [`decide`] works out each file's row from
//! those facts alone; it reads nothing. [`publish`] decides nothing and reads no linked file: it compares what prepare saw with what is
//! there now, saves each `ready` file's prepared bytes as `file.save` saves them, and records the reads. A preview is prepare alone; a
//! write prepares again, and writes nothing unless the token of what it found is the token of the preview it was given. A caller that kept
//! a preview's plan ([`Session::preview_link_values`]) may offer it to that write ([`Session::offer_link_values`]), which then doesn't
//! prepare again while everything the plan was worked out from is as it was.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use solidcraft_doc::config::{RuleEffect, RuleTrace};
use solidcraft_doc::link_values::{BodiesReason, FileSeen, ValueState, compare_value};
use solidcraft_doc::{DesignLink, Document, FeatureKind};
use solidcraft_io::design_lock::{self, FileStamp};

use super::super::design_link::{absolute, compared, link_paths, real_file, resolve};
use super::super::file;
use super::parameters::{collect_kept, link_facts, settable, with_own_report, without_drive};
use crate::params::bad;
use crate::schema::component_write_values::{WriteChange, WriteFileRow, WriteLinkValuesResult, WritePlacement, WriteReason, WriteState};
use crate::{EngineError, Result, Session};

const CMD: &str = "component.write_link_values";

/// What is known of one placement of a file: a linked component of this design that links it.
#[derive(Clone, Debug, Default)]
pub(super) struct PlacementFacts {
    pub component: u64,
    pub name: String,
    /// The name it links the file by, whole.
    pub linked: String,
    /// Why it can't read the file whatever the file holds: its name is refused, or its linked bodies are gone.
    pub refused: Option<String>,
    /// Why it keeps its bodies: what it passes now is not what they were made with.
    pub kept: Option<String>,
    /// Whether its record of the file is the bytes read now; `None`: it has no record.
    pub as_read: Option<bool>,
    /// Its name is not the file's own resolved path (a symbolic link on the way).
    pub named_otherwise: bool,
    pub configuration: bool,
    /// What it asks the file for: the values it passes (`DesignLink::parameters`), none when it passes none ([`Document::link_passes_values`]).
    pub asked: BTreeMap<String, String>,
    /// The values its build of the file applies (`DesignLink::parameters`), a generator's too, which it does not ask.
    pub builds_with: BTreeMap<String, String>,
}

/// What is known of one file this design links directly. `path` is its real one, for comparing; a refused name is given as it is.
#[derive(Clone, Debug, Default)]
pub(super) struct FileFacts {
    pub path: String,
    pub placements: Vec<PlacementFacts>,
    /// Why its bytes can't be read, or can't be read as a design.
    pub unreadable: Option<String>,
    /// The digest of its bytes; `None`: they can't be read.
    pub digest: Option<String>,
    /// The path it was read through and its size and time just before, also of one that can't be read; `None`: a name that is refused.
    pub seen: Option<(String, Option<FileStamp>)>,
    /// A newer SolidCraft saved it with something this version keeps but can't read.
    pub newer: bool,
    /// It carries signature records, valid or not.
    pub signed: bool,
    /// It or its backup is open in a tab, or is this design's own file.
    pub in_tab: bool,
    /// The real path of its backup, which its save replaces; `None`: a name that is refused.
    pub backup: Option<String>,
    /// The files its own links and its drawings' sources lead to, each as it names them.
    pub names: BTreeSet<String>,
    /// Who names its backup among the designs read here ([`name_backups`]), in the words said: "this design links".
    pub backup_named: Option<String>,
    pub chosen: bool,
    /// Its own values, as a link records them (`Document::own_parameter_values`).
    pub own: BTreeMap<String, String>,
    /// Its number parameters a value is written to: each a plain value that no rule drives. Any other is only checked.
    pub writable: BTreeSet<String>,
    /// Its text parameters: never written, never a reason.
    pub text: BTreeSet<String>,
    /// What preparing it at the new values gave; `None`: not prepared.
    pub prepared: Option<Prepared>,
}

/// A file prepared in memory at the new values.
#[derive(Clone, Debug, Default)]
pub(super) struct Prepared {
    /// Why it does not rebuild at them.
    pub fails: Option<String>,
    /// Its own values once they are set, as [`FileFacts::own`] says them.
    pub evaluated: BTreeMap<String, String>,
}

/// One reason a file is left out, and what is said.
type Reason = (WriteReason, String);

/// The parameters written in `f`, each with what it is asked: those it holds as a plain value that does not agree with every ask. A
/// formula's value is only checked.
fn written(f: &FileFacts) -> BTreeMap<&String, Vec<&String>> {
    let mut asked: BTreeMap<&String, Vec<&String>> = BTreeMap::new();
    for (name, value) in f.placements.iter().flat_map(|p| &p.asked).filter(|(name, _)| f.writable.contains(*name)) {
        asked.entry(name).or_default().push(value);
    }
    asked.retain(|name, asked| !f.own.get(*name).is_some_and(|old| asked.iter().all(|new| compare_value(old, new) == ValueState::Equal)));
    asked
}

/// The parameters written that two placements of `f` ask different values of. Two asks that can't be compared are no conflict: the saved
/// file must then hold each, which it can't be shown to.
fn conflicts(f: &FileFacts) -> Vec<&String> {
    let differ = |vs: &[&String]| vs.iter().enumerate().any(|(i, a)| vs[i + 1..].iter().any(|b| compare_value(a, b) == ValueState::Differs));
    written(f).into_iter().filter(|(_, asked)| differ(asked)).map(|(name, _)| name).collect()
}

/// The values written to `f`.
fn changes(f: &FileFacts) -> Vec<WriteChange> {
    let change = |(name, asked): (&String, Vec<&String>)| {
        let new = asked.first()?.to_string();
        Some(WriteChange { old: f.own.get(name).cloned(), name: name.clone(), new })
    };
    written(f).into_iter().filter_map(change).collect()
}

/// The reasons the facts gathered before anything is prepared give (the first eleven).
fn reasons_before_preparing(f: &FileFacts) -> Vec<Reason> {
    let mut r = Vec::new();
    let first = |what: &dyn Fn(&PlacementFacts) -> Option<String>| f.placements.iter().find_map(what);
    if let Some(why) = f.unreadable.clone().or_else(|| first(&|p| p.refused.clone())) {
        r.push((WriteReason::Unreadable, why));
    }
    if let Some(why) = first(&|p| p.kept.as_ref().map(|why| format!("{} keeps its bodies: {why}", p.name))) {
        r.push((WriteReason::KeptBodies, why));
    }
    let not_as_read = |p: &PlacementFacts| match p.as_read {
        Some(true) => None,
        Some(false) => Some(format!("it changed since {} read it: run Update Links before writing values", p.name)),
        None => Some(format!("{} has no record of what it read from it: run Update Links before writing values", p.name)),
    };
    if let Some(why) = first(&not_as_read) {
        r.push((WriteReason::NotAsRead, why));
    }
    if let Some(why) = first(&|p| p.named_otherwise.then(|| format!("{} links it as {}, through a symbolic link", p.name, p.linked))) {
        r.push((WriteReason::NamedOtherwise, why));
    }
    if f.newer {
        r.push((WriteReason::Newer, "saved by a newer SolidCraft, with something this version keeps but can't read".into()));
    }
    if f.signed {
        r.push((WriteReason::Signed, "signed design: not written yet".into()));
    }
    if f.in_tab {
        r.push((WriteReason::OpenInTab, "open in a tab: write from there, or close it".into()));
    } else if let Some(who) = &f.backup_named {
        let backup = solidcraft_io::backup_path(Path::new(&f.path));
        let name = backup.file_name().unwrap_or_default().to_string_lossy();
        r.push((WriteReason::OpenInTab, format!("its backup `{name}` is a file {who}")));
    }
    if let Some(why) = first(&|p| p.configuration.then(|| format!("{} selects a configuration", p.name))) {
        r.push((WriteReason::Configuration, why));
    }
    let conflicts = conflicts(f);
    if !conflicts.is_empty() {
        let said = |name: &&String| {
            let each = f.placements.iter().filter_map(|p| Some(format!("{} {}", p.name, p.asked.get(*name)?)));
            format!("`{name}`: {}", each.collect::<Vec<_>>().join(", "))
        };
        r.push((
            WriteReason::Conflict,
            format!("its placements ask for different values: {}", conflicts.iter().map(said).collect::<Vec<_>>().join("; ")),
        ));
    }
    if !f.chosen {
        r.push((WriteReason::NotChosen, "outside the selection".into()));
    }
    r
}

/// Whether `f` is prepared: nothing stops it and it has values to write.
pub(super) fn needs_preparing(f: &FileFacts) -> bool {
    reasons_before_preparing(f).is_empty() && !changes(f).is_empty()
}

/// Every reason `f` is left out: each one stops it.
fn reasons(f: &FileFacts) -> Vec<Reason> {
    let mut r = reasons_before_preparing(f);
    let writes = !changes(f).is_empty();
    // A file with nothing to write holds its own values; one with values to write holds what preparing it gave.
    let held = match (&f.prepared, writes) {
        (Some(prepared), true) => {
            if let Some(why) = &prepared.fails {
                r.push((WriteReason::DoesNotRebuild, why.clone()));
            }
            Some(&prepared.evaluated)
        }
        (None, true) => {
            r.push((WriteReason::DoesNotRebuild, "it was not prepared at the new values".into()));
            None
        }
        (_, false) => Some(&f.own),
    };
    if let Some(held) = held {
        let off: Vec<String> = f
            .placements
            .iter()
            .flat_map(|p| &p.asked)
            .filter(|(name, _)| !f.text.contains(*name))
            .filter(|(name, asked)| held.get(*name).is_none_or(|v| compare_value(v, asked) != ValueState::Equal))
            .map(|(name, asked)| {
                format!("`{name}` would be {}, not {asked}", held.get(name).map_or("no value it can be shown to hold", String::as_str))
            })
            .collect();
        if !off.is_empty() {
            r.push((WriteReason::NotAsPassed, format!("a formula or a rule in the file decides otherwise: {}", off.join("; "))));
        }
    }
    r
}

/// Each file's row, from its facts alone, in path order.
pub(super) fn decide(facts: &[FileFacts]) -> Vec<WriteFileRow> {
    let mut rows: Vec<WriteFileRow> = facts.iter().map(row).collect();
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    rows
}

fn row(f: &FileFacts) -> WriteFileRow {
    let placements = f.placements.iter().map(|p| WritePlacement { component: p.component, name: p.name.clone(), values: p.asked.clone() }).collect();
    let (state, changes, reason, detail) = match reasons(f).into_iter().min() {
        Some((reason, why)) => (WriteState::LeftOut, Vec::new(), Some(reason), Some(why)),
        None => match changes(f) {
            changes if changes.is_empty() => (WriteState::Unchanged, changes, None, None),
            changes => (WriteState::Ready, changes, None, None),
        },
    };
    WriteFileRow { path: f.path.clone(), placements, state, changes, reason, detail, backup: None }
}

/// A name, as the file it leads to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Named {
    /// The file's real path (its own text when there is no such file), in the one form paths are compared in.
    File(String),
    /// A name refused before the disk may be asked anything about it (a network location not allowed, a device), as given.
    Refused(String),
}

/// Why the name `name` in the design at `own` is refused before the disk is asked anything: a network location or a device by its text, or
/// a file outside the caller's folders.
fn refused(own: Option<&str>, name: &str) -> Option<String> {
    let whole = absolute(&resolve(own, name)).display().to_string();
    asked_of(Path::new(&whole));
    let checked = solidcraft_io::vfs::design_path_refusal(name, own).map_or(Ok(()), |_| solidcraft_io::vfs::check_design_path(name, own));
    checked.and_then(|()| solidcraft_io::vfs::check_design_path(&whole, own)).err().map(|e| e.to_string())
}

/// What the link or chosen name `name` of the design at `own` leads to: its `..` goes by its text, as when it is read.
fn named(own: Option<&str>, name: &str) -> Named {
    let whole = resolve(own, name);
    match refused(own, name) {
        None => Named::File(real(&absolute(&whole))),
        Some(_) => Named::Refused(whole.display().to_string()),
    }
}

/// The real path of `opened`, in the one form paths are compared in; of a file that is missing, that of its folder goes before its name.
fn real(opened: &Path) -> String {
    asked_of(opened);
    let missing = || Some(real_file(opened.parent()?)?.join(opened.file_name()?));
    compared(&real_file(opened).or_else(missing).unwrap_or_else(|| absolute(opened)))
}

/// The file a tab opened by `name` leads to now, as it compares with a linked one: the disk works out its `..`, as when it was opened. The
/// window opened it, so its own server may be asked, whoever's command this is. `None`: a device.
fn opened_file(name: &str) -> Option<String> {
    solidcraft_io::vfs::design_path_refusal(name, Some(name)).is_none().then(|| real(Path::new(name)))
}

/// The file the link name `name` (a component link's or a drawing source's) of the design at `own` leads to now, whoever's command this is: the master's links are the master's, as
/// its tabs are the window's. `None`: a device, or a server that is not allowed.
fn linked_file(own: Option<&str>, name: &str) -> Option<String> {
    let whole = absolute(&resolve(own, name));
    let allowed = |name: &str| solidcraft_io::vfs::design_path_refusal(name, own).is_none();
    (allowed(name) && allowed(&whole.display().to_string())).then(|| real(&whole))
}

/// What a call asks for.
struct Request {
    component: Option<u64>,
    files: Option<Vec<Named>>,
    /// As given, for the token: an omitted key is not an empty one.
    given: Value,
}

impl Request {
    /// A component chosen for a preview that is gone, or links no file, by the time of the write chooses nothing: the write then answers
    /// with the new preview.
    fn read(s: &Session, p: &Value, write: bool) -> Result<Request> {
        let component = match p.get("component") {
            None | Some(Value::Null) => None,
            Some(_) => match super::component_key(s, p, "component", CMD) {
                Ok(comp) if s.doc.links.contains_key(&comp) => Some(comp),
                _ if write => Some(u64::MAX),
                Ok(_) => return Err(bad(CMD, "that component links no design file")),
                Err(e) => return Err(e),
            },
        };
        let files = match p.get("files") {
            None | Some(Value::Null) => None,
            Some(Value::Array(list)) => {
                let file = |v: &Value| v.as_str().map(|f| named(s.path.as_deref(), f));
                Some(list.iter().take_while(going).map(file).collect::<Option<Vec<_>>>().ok_or_else(|| bad(CMD, "`files` must be a list of paths"))?)
            }
            Some(_) => return Err(bad(CMD, "`files` must be a list of paths")),
        };
        let mut given = p.clone();
        if let Some(given) = given.as_object_mut() {
            given.retain(|key, _| key != "dry_run" && key != "preview");
        }
        Ok(Request { component, files, given })
    }

    /// A refused name chooses nothing.
    fn chooses(&self, file: &Named, placements: &[Placement]) -> bool {
        self.component.is_none_or(|c| placements.iter().any(|p| p.component == c))
            && self.files.as_ref().is_none_or(|files| matches!(file, Named::File(_)) && files.contains(file))
    }
}

/// One direct link of this design to a design file, before its file is read.
struct Placement<'a> {
    component: u64,
    link: &'a DesignLink,
    whole: PathBuf,
    refused: Option<String>,
    named_otherwise: bool,
}

/// A file's bytes and stamp, with the path they were read through: the one a write saves to.
struct Read {
    file: PathBuf,
    bytes: Vec<u8>,
    disk: Option<FileStamp>,
}

/// A prepared file's save, made before anything is written.
struct Save {
    file: String,
    session: Session,
    container: bool,
    encoded: file::Encoded,
    /// The digest a link keeps of the bytes.
    digest: String,
    /// The digest of the design they hold ([`content`]), which the token binds.
    content: String,
}

/// What a preview shows and a write carries out, with what it was worked out from.
pub struct Plan {
    files: Vec<(WriteFileRow, Option<Save>)>,
    token: String,
    request: Value,
    doc: Arc<Document>,
    design: craft_plugin::DesignToken,
    path: Option<String>,
    tabs: Vec<String>,
    preferences: Preferences,
    /// [`FileFacts::seen`] of each file.
    stamps: Vec<(String, Option<FileStamp>)>,
}

impl Plan {
    /// Whether the design and the tabs are the ones it was worked out from.
    fn fits(&self, s: &Session) -> bool {
        Arc::ptr_eq(&self.doc, &s.doc) && self.design == s.design_token() && self.path == s.path && self.tabs == s.open_designs.files()
    }

    /// Whether everything it was worked out from is as it was: the design and the tabs, the preferences, and each file's size and time,
    /// whether it is written or not. No file is read.
    pub fn is_current(&self, s: &Session) -> bool {
        self.fits(s) && self.preferences == Preferences::of(s) && self.stamps.iter().all(|(name, then)| stamp(name) == *then)
    }

    fn rows(&self) -> Vec<WriteFileRow> {
        self.files.iter().map(|(row, _)| row.clone()).collect()
    }
}

/// What the thread that asks for a preview holds and a prepare reads, for a thread that makes it: the one place where such a member is added.
pub struct Caller {
    /// The folders it may read, and the hosts allowed for this one action.
    access: solidcraft_io::vfs::ThreadContext,
}

impl Caller {
    /// This thread's.
    pub fn current() -> Self {
        Self { access: solidcraft_io::vfs::ThreadContext::current() }
    }

    fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        self.access.run(f)
    }
}

/// Every preference that Preferences applies at once and [`prepare`] reads: the one place where such a preference is added.
#[derive(PartialEq)]
struct Preferences {
    validation: solidcraft_kernel::Validation,
    largest_files: solidcraft_io::limits::FileLimits,
    largest_sketch: usize,
    heals: bool,
}

impl Preferences {
    fn of(s: &Session) -> Self {
        Self {
            validation: s.validation(),
            largest_files: solidcraft_io::limits::effective(),
            largest_sketch: solidcraft_sketch::limits::max_points(),
            heals: solidcraft_kernel::heals_tolerance_defects(),
        }
    }
}

fn stamp(name: &str) -> Option<FileStamp> {
    asked_of(Path::new(name));
    design_lock::stamp(name)
}

/// Whether a prepare goes on to its next file: asked before each, in every loop over files. What a cancelled one found is never used.
fn going<T>(_: &T) -> bool {
    !solidcraft_doc::progress::cancelled()
}

/// What writing `request` would do. It changes nothing, in this design or on disk. `None`: cancelled.
fn prepare(s: &Session, request: &Request) -> Option<Plan> {
    // Taken before anything is read.
    let (tabs, preferences) = (s.open_designs.files(), Preferences::of(s));
    let (facts, mut saves) = gather(s, request, &tabs);
    let files: Vec<_> = decide(&facts)
        .into_iter()
        .map(|row| {
            let save = (row.state == WriteState::Ready).then(|| saves.remove(&row.path)).flatten();
            (row, save)
        })
        .collect();
    let design = s.design_token();
    let candidates: Vec<_> = facts.iter().map(|f| (&f.path, &f.digest)).collect();
    let rows: Vec<_> = files.iter().map(|(row, save)| (row, save.as_ref().map(|s| &s.content))).collect();
    let bound = json!({"design": [design.document_id, design.revision, s.path], "tabs": tabs, "files": candidates, "request": request.given,
        "rows": rows});
    let token = DesignLink::file_digest(&serde_json::to_vec(&bound).unwrap_or_default());
    cancel_before(usize::MAX);
    let (doc, path, request) = (s.doc.clone(), s.path.clone(), request.given.clone());
    let stamps = facts.iter().filter_map(|f| f.seen.clone()).collect();
    let plan = Plan { files, token, request, doc, design, path, tabs, preferences, stamps };
    (!solidcraft_doc::progress::cancelled()).then_some(plan)
}

/// Every fact about every file this design links directly and every placement of it, then the saves of the files no fact stops, prepared
/// at the new values. Reads files; writes none.
fn gather(s: &Session, request: &Request, tabs: &[String]) -> (Vec<FileFacts>, BTreeMap<String, Save>) {
    let own_path = s.path.as_deref();
    let mut by_file: BTreeMap<Named, Vec<Placement>> = BTreeMap::new();
    for (component, link) in s.doc.links.iter().filter(|(_, l)| l.is_design() && !l.path.is_empty()).take_while(going) {
        // What the name refuses is known from its text and the design, before the disk is asked anything about it; a placement whose
        // linked bodies are gone still names its file.
        let (file, whole) = (named(own_path, &link.path), absolute(&resolve(own_path, &link.path)));
        let gone = !matches!(s.doc.feature(link.feature).filter(|f| f.component == *component).map(|f| &f.kind), Some(FeatureKind::Import { .. }));
        let refused = refused(own_path, &link.path)
            .or_else(|| gone.then(|| format!("its linked bodies (feature {}) are gone; break the link or insert the design again", link.feature)));
        let named_otherwise = matches!(&file, Named::File(real) if *real != compared(&whole));
        by_file.entry(file).or_default().push(Placement { component: *component, link, whole, refused, named_otherwise });
    }
    // This design's own file is never one of its rows (a design saved over a file it links).
    let own = own_path.and_then(opened_file);
    if let Some(own) = &own {
        by_file.remove(&Named::File(own.clone()));
    }
    let open = tabs.iter().take_while(going).filter_map(|name| opened_file(name)).chain(own).collect();
    let linked = link_paths(&s.doc).take_while(going).filter_map(|path| linked_file(own_path, path)).collect();
    // A file is written when a link passes it values; every link to it is then one of its placements.
    by_file.retain(|_, placements| placements.iter().any(|p| s.doc.link_passes_values(p.component)));
    let facts = |(file, placements): (&Named, &Vec<Placement>)| file_facts(s, request, &open, file, placements);
    let (mut facts, reads): (Vec<_>, Vec<_>) = by_file.iter().take_while(going).map(facts).unzip();
    name_backups(&linked, &mut facts);
    let mut saves = BTreeMap::new();
    for (f, read) in facts.iter_mut().zip(&reads).filter(|(f, _)| needs_preparing(f)).take_while(going) {
        let Some(read) = read else { continue };
        let (prepared, save) = prepare_file(read, &changes(f), &builds(f), s.validation());
        f.prepared = Some(prepared);
        saves.extend(save.map(|save| (f.path.clone(), save)));
    }
    (facts, saves)
}

/// Who names each file's backup, which its save replaces, among every design read here: this design (`design`: the files its links and
/// its drawings' sources lead to), the file itself, then the other files in path order, whatever their rows; each name as the design
/// that holds it makes it whole. Names are compared, so a file reached under another name (a link to it, another spelling) is not found,
/// and a font file a sketch text reads is not asked. A design further down is read only by a rebuild, and is not asked.
fn name_backups(design: &BTreeSet<String>, facts: &mut [FileFacts]) {
    let names: Vec<(String, BTreeSet<String>)> = facts.iter().map(|f| (f.path.clone(), f.names.clone())).collect();
    for f in facts.iter_mut() {
        let Some(backup) = &f.backup else { continue };
        let by = |(path, _): &&(String, BTreeSet<String>)| match path == &f.path {
            true => "it links itself".to_string(),
            false => format!("`{}` links", Path::new(path).file_name().unwrap_or_default().to_string_lossy()),
        };
        let other = names.iter().filter(|(_, names)| names.contains(backup)).min_by_key(|(path, _)| *path != f.path);
        f.backup_named = design.contains(backup).then(|| "this design links".to_string()).or_else(|| other.as_ref().map(by));
    }
}

/// The facts of one file, from one read of it, and that read (its stamp taken just before). `open`: the files of the tabs and this design's.
fn file_facts(s: &Session, request: &Request, open: &BTreeSet<String>, file: &Named, placements: &[Placement]) -> (FileFacts, Option<Read>) {
    let path = match file {
        Named::File(path) | Named::Refused(path) => path.clone(),
    };
    // A refused name is never read, whatever else names it.
    let reader = match file {
        Named::File(_) => placements.iter().find(|p| !p.named_otherwise).or(placements.first()),
        Named::Refused(_) => None,
    };
    let seen = reader.map(|p| p.whole.display().to_string()).map(|name| {
        let then = stamp(&name);
        (name, then)
    });
    let read = reader.inspect(|p| asked_of(&p.whole)).map(|p| super::read_link(&p.whole, s.path.as_deref(), false).map_err(|e| e.to_string()));
    let bytes = read.as_ref().and_then(|read| read.as_ref().ok());
    let digest = bytes.map(|bytes| DesignLink::file_digest(bytes));
    let doc = bytes.map(|bytes| super::read_document(Path::new(&path), bytes, false).map(|(doc, _)| doc).map_err(|e| e.to_string()));
    let unreadable = match (&read, &doc) {
        (Some(Err(why)), _) | (_, Some(Err(why))) => Some(why.clone()),
        _ => None,
    };
    let doc = doc.and_then(std::result::Result::ok);
    let disk = seen.as_ref().and_then(|(_, then)| *then);
    let mut f = FileFacts { chosen: request.chooses(file, placements), digest, seen, ..FileFacts::default() };
    // A write replaces the file and its backup.
    if matches!(file, Named::File(_)) {
        let backup = real(&solidcraft_io::backup_path(Path::new(&path)));
        f.in_tab = open.contains(&path) || open.contains(&backup);
        f.backup = Some(backup);
        // Its own links and its drawings' sources, as it names them.
        let names = |doc: &Document| link_paths(doc).filter_map(|name| linked_file(Some(&path), name)).collect();
        f.names = doc.as_ref().map(names).unwrap_or_default();
    }
    for p in placements {
        let as_read = p.link.file_sha256.as_ref().map(|_| bytes.is_some_and(|bytes| super::link_holds(p.link, bytes)));
        f.placements.push(PlacementFacts {
            component: p.component,
            name: s.doc.components.iter().find(|c| c.id == p.component).map_or_else(|| p.component.to_string(), |c| c.name.clone()),
            linked: p.whole.display().to_string(),
            refused: p.refused.clone(),
            kept: kept(s, p.link, as_read, unreadable.as_deref(), doc.as_ref()),
            as_read,
            named_otherwise: p.named_otherwise,
            configuration: p.link.configuration.is_some(),
            asked: if s.doc.link_passes_values(p.component) { p.link.parameters.clone() } else { Default::default() },
            builds_with: p.link.parameters.clone(),
        });
    }
    if let Some(doc) = &doc {
        f.newer = doc.newer_file.is_some() || doc.drawings.iter().any(|drawing| drawing.newer_file.is_some());
        f.signed = bytes.is_some_and(|bytes| signed(bytes));
        f.own = doc.own_parameter_values();
        let driven = |name: &str| {
            let drives = |effect: &_| matches!(effect, solidcraft_doc::config::RuleEffect::DriveParameter { parameter, .. } if parameter == name);
            doc.configs.rules.iter().any(|r| r.enabled && drives(&r.effect))
        };
        for p in &doc.params {
            if settable(doc, p) {
                if solidcraft_doc::expr::is_literal(&p.expr) && !driven(&p.name) {
                    f.writable.insert(p.name.clone());
                }
            } else if !p.model {
                f.text.insert(p.name.clone());
            }
        }
        f.text.extend(doc.text_params.iter().map(|t| t.name.clone()));
    }
    (f.path, f.unreadable) = (path, unreadable);
    let read = reader.zip(read.and_then(std::result::Result::ok)).map(|(p, bytes)| Read { file: p.whole.clone(), bytes, disk });
    (f, read)
}

/// Whether the design file `bytes` carries signature records (only a container can), valid or not.
fn signed(bytes: &[u8]) -> bool {
    solidcraft_io::DesignContainerReader::new(std::io::Cursor::new(bytes)).is_ok_and(|reader| reader.has_provenance())
}

/// Why `link`'s bodies were not made with the values it passes now, in the words a value edit has for it; `None` when they were. A link
/// that keeps no list of its design's parameters (an older one) is compared with the ones in `doc`, its file as read.
fn kept(s: &Session, link: &DesignLink, as_read: Option<bool>, unreadable: Option<&str>, doc: Option<&Document>) -> Option<String> {
    let seen = match (unreadable, as_read) {
        (Some(_), _) => FileSeen::Missing,
        (None, Some(true)) => FileSeen::Current,
        (None, Some(false)) => FileSeen::Changed,
        (None, None) => FileSeen::Unchecked,
    };
    let mut link = link.clone();
    if let Some(doc) = doc.filter(|_| link.parameter_units.is_empty() && seen == FileSeen::Current) {
        link.parameter_units = doc.params.iter().filter(|p| settable(doc, p)).map(|p| (p.name.clone(), p.unit.clone())).collect();
    }
    let facts = link_facts(s, &link, seen);
    if facts.passes_other_values == Ok(false) && !facts.new_match {
        return None;
    }
    Some(match facts.bodies_reasons().next()? {
        BodiesReason::FileMissing => unreadable.unwrap_or_default().to_owned(),
        BodiesReason::NotChecked => "it has no record of what it last read; Update Links reads it".into(),
        BodiesReason::FileChanged => "its file changed since this design last read it; Update Links takes in the change".into(),
        BodiesReason::Expression(why) => why,
        BodiesReason::OtherValues | BodiesReason::NewMatch => "its bodies were made with other values than this design passes it now".into(),
    })
}

/// Each set of values the placements of `f` build it with, once, and whether a generator's placement (which asks none) does; none for
/// a placement that passes none.
fn builds(f: &FileFacts) -> Vec<(Vec<(String, String)>, bool)> {
    let sets: BTreeSet<(Vec<_>, bool)> = f.placements.iter().map(|p| (p.builds_with.clone().into_iter().collect(), p.asked.is_empty())).collect();
    sets.into_iter().filter(|(set, _)| !set.is_empty()).collect()
}

/// Why a placement builds `doc`, a file as it would be written, differently, for each set of values in `builds`. As a link
/// build does: the values it passes (a generator's too) within the limits the part declares, with its rules' drives and suppressions
/// (`set_parameters_within_limits`), which the file's own edit runs only for a rule enforced on edit. It differs when its rules change
/// the build of the same values set without them, when a generator's placement, which asks nothing, sets other values, or when the values
/// it asks evaluate other than the file's (`NotAsPassed` holds them only to 1e-9, and passes text over).
fn builds_differently(doc: &Document, builds: &[(Vec<(String, String)>, bool)]) -> Option<String> {
    builds.iter().find_map(|(pairs, generator)| {
        let (mut as_link, mut as_asked) = (doc.clone(), doc.clone());
        let trace = match as_link.set_parameters_within_limits(pairs).and_then(|trace| as_asked.change_params_atomic(pairs).map(|()| trace)) {
            Ok(trace) => trace,
            Err(e) => return Some(format!("its placements could not build it with these values: {e}")),
        };
        let drives = |t: &&RuleTrace| t.matched && matches!(t.effect, RuleEffect::DriveParameter { .. } | RuleEffect::DriveSuppression { .. });
        let rules: Vec<String> = trace.iter().filter(drives).map(|t| format!("rule `{}`", t.name)).collect();
        let cause = if as_link != as_asked {
            rules.join(", ") + " changes it"
        } else if *generator && as_asked != *doc {
            "a generator's placement passes it other values".into()
        } else {
            format!("with the values a placement asks, `{}` is other than it would be written", value_differs(&as_asked, doc)?)
        };
        Some(format!("a placement builds it differently from how it would be written: {cause}"))
    })
}

/// The first parameter `a` evaluates other than `b` does, the user's before a feature's: a number beyond a relative 1e-12, which a unit's
/// round trip stays within, or a text at all.
fn value_differs(a: &Document, b: &Document) -> Option<String> {
    let (ours, theirs) = (a.param_values().0, b.param_values().0);
    let near = |x: &solidcraft_doc::expr::Value, y: &solidcraft_doc::expr::Value| {
        (x.len, x.ang, x.mass) == (y.len, y.ang, y.mass) && (x.v - y.v).abs() <= 1e-12 * x.v.abs().max(y.v.abs())
    };
    let differs = |name: &&String| ours.get(*name).is_some_and(|x| theirs.get(*name).is_none_or(|y| !near(x, y)));
    let numbers = a.params.iter().filter(|p| !p.model).map(|p| &p.name).chain(ours.keys()).find(differs);
    // One pass by name, linear: a literal text compared as it stands, only a built one evaluated.
    let their_texts: BTreeMap<_, _> = b.text_params.iter().map(|t| (t.name.as_str(), t)).collect();
    let evaluated = |name: &String| a.text_value(name, &ours).ok() != b.text_value(name, &theirs).ok();
    let literal =
        |t: &&solidcraft_doc::text_params::TextParam| their_texts.get(t.name.as_str()).filter(|u| !t.built && !u.built).map(|u| u.text != t.text);
    let texts = || a.text_params.iter().find(|t| literal(t).unwrap_or_else(|| evaluated(&t.name))).map(|t| &t.name);
    numbers.or_else(texts).cloned()
}

/// `read` prepared in memory at the values `changes` gives it, as `file.save` would then write it.
fn prepare_file(
    read: &Read,
    changes: &[WriteChange],
    builds: &[(Vec<(String, String)>, bool)],
    validation: solidcraft_kernel::Validation,
) -> (Prepared, Option<Save>) {
    asked_of(&read.file);
    let path = read.file.display().to_string();
    let mut session = match file::opened_from_bytes(&path, &read.bytes, read.disk, validation, true) {
        Ok(session) => session,
        Err(e) => return (Prepared { fails: Some(e.to_string()), ..Prepared::default() }, None),
    };
    let set: serde_json::Map<String, Value> = changes.iter().map(|c| (c.name.clone(), Value::String(c.new.clone()))).collect();
    let (changed, kept) =
        collect_kept(|| with_own_report(|| crate::frames::apart(|| session.execute("parameters.change", &json!({"changes": set})))));
    let failing = session.model.results.iter().find_map(|r| {
        let name = session.doc.feature(r.id).map_or_else(|| r.id.to_string(), |f| f.name.clone());
        Some(format!("feature {name} fails: {}", r.error.as_ref()?))
    });
    let refused = || builds_differently(&session.doc, builds);
    // A link builds only a design with a solid body: the file's own edit can suppress its last one (a rule that reads a value changed).
    let bodiless = || super::session_bodies(&session, &path, false, false).err().map(|e| e.to_string());
    let fails = changed.err().map(|e| e.to_string()).or_else(|| kept.into_iter().next()).or(failing).or_else(bodiless).or_else(refused);
    let evaluated = session.doc.own_parameter_values();
    #[cfg(test)]
    assert!(!PANIC_PREPARING.with(std::cell::Cell::get), "a test's panic");
    #[cfg(test)]
    if ALTER_PREPARED.with(std::cell::Cell::get) {
        session.doc_mut().name.push('2');
    }
    let container = solidcraft_io::is_design_container(&read.bytes);
    let made = match fails {
        Some(why) => Err(why),
        None => file::save_bytes(&mut session, &path, container).map_err(|e| e.to_string()).and_then(|encoded| {
            unbuilt(&path, &encoded.bytes, validation).map_or(Ok(()), Err)?;
            let content = content(&encoded.bytes, container).map_err(|e| e.to_string())?;
            Ok(Save { digest: super::digest_kept(&encoded.bytes), file: path, session, container, encoded, content })
        }),
    };
    match made {
        Ok(save) => (Prepared { fails: None, evaluated }, Some(save)),
        Err(why) => (Prepared { fails: Some(why), evaluated }, None),
    }
}

/// Why the file in `bytes` does not build opened as opening it would, rebuilt from its features rather than the model of the copy kept open.
fn unbuilt(path: &str, bytes: &[u8], validation: solidcraft_kernel::Validation) -> Option<String> {
    let built = file::opened_from_bytes(path, bytes, None, validation, false).and_then(|s| super::session_bodies(&s, path, false, false));
    built.err().map(|e| format!("opened fresh from the bytes it would be written with, it does not build: {e}"))
}

/// The digest of the design in the bytes a file is saved with: a container's document and every part a signature covers, not its caches,
/// whose model cache records how long each feature took to rebuild, so its bytes are never the same twice.
fn content(bytes: &[u8], container: bool) -> solidcraft_io::Result<String> {
    if !container {
        return Ok(DesignLink::file_digest(bytes));
    }
    solidcraft_io::design_content_sha256(bytes)
}

/// Carry out `plan` in the design it was worked out from, when that and the tabs are as they were and `preview` is its token: save each
/// `ready` file, in path order, and record in this design what each saved file holds. Otherwise nothing is written and the plan comes back.
/// `None`: cancelled before the first save.
fn publish(s: &mut Session, plan: Plan, preview: &str) -> Result<Option<std::result::Result<Vec<WriteFileRow>, Plan>>> {
    if s.open_designs.copy {
        return Err(bad(CMD, "values are written from the open design, not from a copy of it"));
    }
    cancel_before(0);
    if solidcraft_doc::progress::cancelled() {
        return Ok(None);
    }
    if plan.token != preview || !plan.fits(s) {
        return Ok(Some(Err(plan)));
    }
    Ok(Some(Ok(without_drive(s, |s| walk(s, plan.files)))))
}

/// Cancel is asked for before each file after the first; a save already begun asks for itself.
fn walk(s: &mut Session, files: Vec<(WriteFileRow, Option<Save>)>) -> Vec<WriteFileRow> {
    let cancelled = solidcraft_doc::progress::cancelled;
    let (mut done, mut begun) = (Vec::new(), false);
    for (n, (mut row, save)) in files.into_iter().enumerate() {
        if let Some(mut save) = save {
            cancel_before(n + 1);
            let stopped = std::mem::replace(&mut begun, true) && cancelled();
            let saved = (!stopped).then(|| file::save_prepared(&mut save.session, &save.file, save.container, save.encoded));
            match saved {
                Some(Ok(_)) => {
                    for placement in &row.placements {
                        if let Some(link) = s.doc_mut().links.get_mut(&placement.component) {
                            link.record_read(save.digest.clone(), Some(&save.session.doc));
                        }
                    }
                    row.state = WriteState::Saved;
                    row.backup = Some(solidcraft_io::backup_path(Path::new(&save.file)).display().to_string());
                }
                Some(Err(e)) if !cancelled() => (row.state, row.detail) = (WriteState::Failed, Some(e.to_string())),
                _ => row.state = WriteState::Cancelled,
            }
        }
        done.push(row);
    }
    done
}

#[cfg(test)]
thread_local! {
    /// Tests: this build's storage keeps no backup, as the browser's.
    pub(super) static BROWSER_STORAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: each file prepared comes out other than the preview's, as when its rebuild used a font that appeared since.
    pub(super) static ALTER_PREPARED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: preparing a file panics.
    pub(super) static PANIC_PREPARING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: Cancel comes, through the watched work's own progress, at this place: 0 as publishing starts, then as the walk
    /// reaches each row (`MAX`: once all is prepared).
    pub(super) static CANCEL_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Tests: Cancel comes as the disk is asked for the file of this number; the files asked for.
    pub(super) static ASKED: std::cell::RefCell<(Option<usize>, Vec<PathBuf>)> = const { std::cell::RefCell::new((None, Vec::new())) };
}

fn cancel_before(place: usize) {
    let _ = place;
    #[cfg(test)]
    if CANCEL_AT.with(std::cell::Cell::get) == Some(place)
        && let Some(progress) = solidcraft_doc::progress::current()
    {
        progress.cancel();
    }
}

/// Tests: the disk is asked for `file`, by a prepare.
fn asked_of(file: &Path) {
    let _ = file;
    #[cfg(test)]
    ASKED.with(|a| {
        let (cancel_at, asked) = &mut *a.borrow_mut();
        asked.push(file.to_path_buf());
        if *cancel_at == Some(asked.len())
            && let Some(progress) = solidcraft_doc::progress::current()
        {
            progress.cancel();
        }
    });
}

fn browser_storage() -> bool {
    #[cfg(test)]
    if BROWSER_STORAGE.with(std::cell::Cell::get) {
        return true;
    }
    cfg!(target_arch = "wasm32")
}

fn refuse_browser() -> Result<()> {
    match browser_storage() {
        true => Err(bad(CMD, "this storage keeps no backup of a file it replaces, so values are not written into linked designs here")),
        false => Ok(()),
    }
}

fn answer(preview: Option<String>, committed: bool, files: Vec<WriteFileRow>, reason: Option<&str>) -> Result<Value> {
    super::reply(CMD, WriteLinkValuesResult { preview, committed, files, reason: reason.map(str::to_owned), param_warnings: Vec::new() })
}

fn cancelled() -> Result<Value> {
    answer(None, false, Vec::new(), Some("cancelled before anything was written"))
}

impl Session {
    /// The reply of a dry run of `component.write_link_values` with the parameters `p`, as `caller` would get it, which changes nothing
    /// here, and its plan to offer to the write; none when it was cancelled.
    pub fn preview_link_values(&self, caller: &Caller, p: &Value) -> Result<(Value, Option<Plan>)> {
        caller.run(|| self.preview_here(p))
    }

    fn preview_here(&self, p: &Value) -> Result<(Value, Option<Plan>)> {
        let spec = crate::find_command(CMD).ok_or_else(|| EngineError::UnknownCommand(CMD.into()))?;
        let mut p = p.as_object().cloned().unwrap_or_default();
        p.insert("dry_run".into(), true.into());
        let p = Value::Object(p);
        self.check_command(spec, &p)?;
        let mut plan = None;
        let dry_run = || {
            refuse_browser()?;
            plan = prepare(self, &Request::read(self, &p, false)?);
            plan.as_ref().map_or_else(cancelled, |plan| answer(Some(plan.token.clone()), false, plan.rows(), None))
        };
        let scope = crate::crash::Scope::enter();
        let checked = || crate::schema::run_read_query_checked(self.param_check, &p, CMD, dry_run);
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(checked));
        drop(scope);
        let reply = reply.map_err(|p| EngineError::Internal(CMD.into(), crate::panic_words(&*p)))??;
        Ok((reply, plan))
    }

    /// Let the next write of the preview `plan` was made for ([`Session::preview_link_values`]) use it.
    pub fn offer_link_values(&mut self, plan: Plan) {
        self.offered_link_values = Some(Box::new(plan));
    }

    /// Whether a plan is offered.
    pub fn link_values_offered(&self) -> bool {
        self.offered_link_values.is_some()
    }

    /// Nothing is offered any more.
    pub fn withdraw_link_values(&mut self) {
        self.offered_link_values = None;
    }
}

/// `component.write_link_values`.
pub(super) fn write_values(s: &mut Session, p: &Value) -> Result<Value> {
    let offered = s.offered_link_values.take();
    refuse_browser()?;
    let dry_run = p.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let preview = p.get("preview").and_then(Value::as_str);
    if !dry_run && preview.is_none() {
        return Err(bad(CMD, "pass `dry_run: true` for a preview, or `preview`: the token a preview returned, to write it"));
    }
    let request = Request::read(s, p, !dry_run)?;
    let usable = |plan: &Plan| !dry_run && preview == Some(plan.token.as_str()) && plan.request == request.given && plan.is_current(s);
    let offered = offered.filter(|plan| usable(plan)).map(|plan| *plan);
    let Some(mut plan) = offered.or_else(|| prepare(s, &request)) else { return cancelled() };
    let mut reason = None;
    if let Some(preview) = preview.filter(|_| !dry_run) {
        let token = plan.token.clone();
        plan = match publish(s, plan, preview)? {
            None => return cancelled(),
            Some(Ok(rows)) => return answer(Some(token), true, rows, None),
            Some(Err(plan)) if plan.fits(s) => plan,
            Some(Err(_)) => match prepare(s, &request) {
                Some(plan) => plan,
                None => return cancelled(),
            },
        };
        reason = Some("this design or a file changed since the preview: nothing was written, and this is the new preview");
    }
    answer(Some(plan.token.clone()), false, plan.rows(), reason)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "component_write_values_tests.rs"]
mod tests;
