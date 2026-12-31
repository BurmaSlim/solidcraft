//! `assembly.update_all_levels`: brings a design up to date through every level of its links. The
//! designs below it that link other designs are updated and saved, each after the ones it links,
//! with the step `assembly.propagate` uses ([`update_parent`]); then this design reads its own
//! links again, as `component.update_links` does.
//!
//! [`walk`] reads every level first. A write follows a preview, through the same [`Levels::run`];
//! the window hands over the one it showed ([`WindowRun`]). Only what the preview planned is
//! saved: every file its update read ([`vfs::recording`]) must be as the preview read it, every file
//! the preview read for it must still be, in its bytes and in where it really is, and each link must
//! have read the file it names.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque, hash_map};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use solidcraft_doc::progress::{Progress, cancelled, outer_item, watch};
use solidcraft_doc::{DesignLink, Document};
use solidcraft_io::design_lock::FileStamp;
use solidcraft_io::safe_write::backup_path;
use solidcraft_io::vfs;

use super::CommandSpec;
use super::component_link::{FileDigests, component_key, file_sha256_against};
use super::design_link::{absolute, component_cycle_error, inside_design_folder, read_linked_file, real_file, resolve};
use super::where_used::{MAX_LINKS, MAX_TOTAL_LINKS, refusal, show, update_parent, work_session};
use crate::params::bad;
use crate::schema::component_link::LinkFailure;
use crate::schema::update_all_levels::{LevelStatus, LevelStep, ThisDesign, UpdateAllLevelsParams, UpdateAllLevelsResult};
use crate::schema::where_used::{MAX_DEPTH, MAX_DESIGNS, PropagateStep};
use crate::schema::{TypedContract, output_schema_for};
use crate::{Result, Session};

const ID: &str = "assembly.update_all_levels";
const CONTRACT: TypedContract<UpdateAllLevelsParams> = TypedContract::new();

pub static COMMANDS: &[CommandSpec] = &[CommandSpec::new(ID, "Update All Levels", crate::checked!("assembly.update_all_levels", update_all_levels))
    .icon("update")
    .noundo()
    .doc_only()
    .any_part()
    .contract(&CONTRACT)
    .output(output_schema_for::<UpdateAllLevelsResult>)
    .params(
        "component?: a linked component (id or name), for its link and the designs below it (default: every link); dry_run?: bool (default true: \
         read and evaluate every level and write nothing) → steps [{path, chain, others, depth, status, why?, updated, unchanged, warnings}], the \
         designs below this one that link other designs, each once and after the designs it links; this_design {updated, unchanged, failed}, \
         saved, cancelled, warnings. status is planned, saved, unchanged, held_back (a design below it was not updated), left_out, failed or \
         cancelled. Without dry_run each design with a link whose file changed, or above one that was saved, has its links updated as \
         component.update_links does and is saved; then this design's own links are updated as one undo step, which undoes nothing in the \
         files saved. A dry run evaluates each design against the designs it links as they are on disk",
    )];

/// How a link stands to the file it names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// The file is the one its design last read.
    Current,
    Changed,
    /// Its design kept no record of what it read, or an importer plugin's file is not read here.
    Unrecorded,
    /// Not read: Update Links says why when the design is updated.
    Unread,
    /// A circuit board that changed. Reading it again reads files no link names.
    Board,
}

/// A file read in the preview, by the path it was read at.
#[derive(Clone)]
struct Seen {
    /// Where it really is.
    real: PathBuf,
    /// The SHA-256 of its bytes; `None`: it could not be read.
    sha256: Option<String>,
}

/// What a save of a design would replace with the version it keeps.
#[derive(Default, PartialEq, Eq)]
enum Backup {
    /// It has no backup: nothing has that name.
    #[default]
    None,
    /// The SHA-256 of the backup's bytes.
    File(String),
    /// A symbolic link, which may lead to a file linked here.
    Link,
    /// There is something, and what is not known.
    Unread,
}

impl Backup {
    fn of(design: &Path) -> Backup {
        let path = backup_path(design);
        let digest = |none| vfs::digest(&show(&path)).map_or(none, Backup::File);
        if cfg!(target_arch = "wasm32") {
            return digest(Backup::None);
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => Backup::Link,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Backup::None,
            _ => digest(Backup::Unread),
        }
    }
}

/// A design below this one that links other designs (the first is this design).
#[derive(Default)]
struct Level {
    path: PathBuf,
    chain: String,
    others: usize,
    depth: u32,
    links: Vec<(PathBuf, State)>,
    /// What the preview of its update read.
    read: BTreeSet<PathBuf>,
    backup: Backup,
    /// The designs it links, by their place in [`Walk::levels`].
    below: BTreeSet<usize>,
    /// The files a save of it would also export.
    exports: Vec<&'static str>,
    /// Why it can't be updated here, whatever changed.
    problem: Option<String>,
}

#[derive(Default)]
struct Walk {
    levels: Vec<Level>,
    files: BTreeMap<PathBuf, Seen>,
}

/// A preview of every level, or the plan of a write that has none.
pub struct Levels {
    component: Option<u64>,
    /// This design when it was made.
    doc: Arc<Document>,
    walk: Walk,
    budget: Budget,
    /// The designs but this one, each after the ones it links.
    order: Vec<usize>,
    steps: Vec<LevelStep>,
    /// What the designs are opened with: the caller's settings when it was made.
    settings: Session,
    access: Access,
}

/// The folders and the servers the caller may use, those of the preferences too. With others an
/// update can read other files, or set a text in another font.
type Access = (Option<vfs::PathScope>, Vec<String>, vfs::NetworkPolicy);

fn access() -> Access {
    (vfs::current_scope(), vfs::current_allowed_hosts(), vfs::network_policy())
}

/// Set by the window on the copy its worker runs on: the run is the window's own. A preview leaves
/// its [`Levels`] here, and the write must be given them.
pub struct WindowRun(pub Option<Box<Levels>>);

fn name(path: &Path) -> String {
    path.file_name().map_or_else(|| show(path), |n| n.to_string_lossy().into_owned())
}

/// A link as the walk follows it: all that is kept of a design read, which can be large.
struct Linked {
    /// The component's name.
    name: String,
    path: String,
    /// An importer reads it, and SolidCraft's own one for circuit boards.
    any: bool,
    board: bool,
    /// The digest of what its design last read.
    kept: Option<String>,
}

/// The most that is kept of the designs below, in bytes.
const MAX_BYTES: usize = 64 << 20;

/// What may still be kept of the designs below: links, and the bytes of names, paths and reasons, in
/// the walk and in the reply. All of it is charged in the preview, before a file is written.
struct Budget {
    links: usize,
    bytes: usize,
}

impl Budget {
    /// Charge what is about to be kept.
    fn take(&mut self, links: usize, bytes: usize) -> Result<()> {
        let left = self.links.checked_sub(links).zip(self.bytes.checked_sub(bytes));
        (self.links, self.bytes) = left.ok_or_else(too_many)?;
        Ok(())
    }

    /// The links of `doc`, or the one of component `only`.
    fn linked(&mut self, doc: &Document, only: Option<u64>) -> Result<Vec<Linked>> {
        let mut out = Vec::new();
        for (c, link) in doc.links.iter().filter(|(c, link)| only.is_none_or(|only| only == **c) && !link.path.is_empty()) {
            let Some(part) = doc.components.iter().find(|part| part.id == *c) else { continue };
            if out.len() == MAX_LINKS {
                return Err(too_many());
            }
            self.take(1, part.name.len() + link.path.len() + link.file_sha256.as_ref().map_or(0, String::len))?;
            let board = link.importer.as_ref().is_some_and(|i| i.is_kicad());
            out.push(Linked {
                name: part.name.clone(),
                path: link.path.clone(),
                any: link.importer.is_some(),
                board,
                kept: link.file_sha256.clone(),
            });
        }
        Ok(out)
    }
}

fn too_many() -> crate::EngineError {
    bad(ID, "more is linked below this design than can be followed, so nothing was updated: update the designs below it one by one")
}

/// Read every level below `s`, nearest first, keeping no more than `budget`.
fn walk(s: &Session, component: Option<u64>, budget: &mut Budget) -> Result<Walk> {
    let own = s.path.as_deref().map(|p| real_file(Path::new(p)).unwrap_or_else(|| absolute(Path::new(p))));
    let top = Level { path: own.clone().unwrap_or_default(), ..Default::default() };
    let mut out = Walk { levels: vec![top], files: BTreeMap::new() };
    let mut known: HashMap<PathBuf, usize> = own.into_iter().map(|path| (path, 0)).collect();
    let mut queue = VecDeque::from([(0, budget.linked(&s.doc, component)?)]);
    // Each file is read once, however many links name it: by where it is, and for a design by the
    // extension that decides how it is read. `None`: it could not be.
    let mut inspected: HashMap<_, Option<(FileDigests, String)>> = HashMap::new();
    while let Some((at, links)) = queue.pop_front() {
        let from = if at == 0 { s.path.clone() } else { Some(show(&out.levels[at].path)) };
        let (chain, depth) = (out.levels[at].chain.clone(), out.levels[at].depth);
        for link in links {
            if cancelled() {
                return Ok(out);
            }
            let mut file = absolute(&resolve(from.as_deref(), &link.path));
            budget.take(0, 2 * size(&file))?;
            // Judged from its text before anything is asked of the disk; the folders the caller may
            // use are asked about the file it resolves to, as opening the design does.
            let refused = vfs::design_path_refusal(&link.path, from.as_deref()).is_some();
            if refused || vfs::check_design_path(&show(&file), from.as_deref()).is_err() {
                out.levels[at].links.push((file, State::Unread));
                continue;
            }
            if link.board
                && let Ok(read) = solidcraft_io::kicad_board_path(&file)
            {
                file = read;
            }
            // A plugin's file outside the design's folder waits for the user's leave.
            if link.any && !link.board && !inside_design_folder(from.as_deref(), &file) {
                out.levels[at].links.push((file, State::Unrecorded));
                continue;
            }
            let real = place(&file);
            let mut bytes = None;
            let found = match inspected.entry((real.clone(), (!link.any).then(|| file.extension().map(|e| e.to_ascii_lowercase())))) {
                hash_map::Entry::Occupied(found) => found.into_mut(),
                hash_map::Entry::Vacant(new) => {
                    #[cfg(test)]
                    tests::at("read");
                    budget.take(0, size(&real) + 384)?;
                    bytes = read_linked_file(&file, from.as_deref(), link.any).ok();
                    new.insert(bytes.as_deref().map(|b| (FileDigests::of_with_whole(b, link.any, true), DesignLink::file_digest(b))))
                }
            };
            let state = match (&*found, link.kept.as_deref()) {
                (None, _) if link.board => State::Board,
                (None, _) => State::Unread,
                (Some((now, _)), Some(kept)) if now.matches(kept) => State::Current,
                _ if link.board => State::Board,
                (Some(_), None) => State::Unrecorded,
                (Some(_), Some(_)) => State::Changed,
            };
            // Its own links are relative to its folder, which is another one seen through the link.
            let aliased = std::fs::symlink_metadata(&file).is_ok_and(|meta| meta.file_type().is_symlink());
            let aliased = aliased.then(|| format!("{} is a symbolic link to it: link the design's own file instead", show(&file)));
            budget.take(0, 3 * size(&real) + 128 + aliased.as_ref().map_or(0, String::len))?;
            let seen = Seen { real: real.clone(), sha256: found.as_ref().map(|(_, sha256)| sha256.clone()) };
            out.files.entry(file.clone()).or_insert_with(|| seen.clone());
            out.levels[at].links.push((file.clone(), state));
            if let Some(&there) = known.get(&real) {
                out.levels[there].others += 1;
                out.levels[there].problem = out.levels[there].problem.take().or(aliased);
                out.levels[at].below.insert(there);
                continue;
            }
            let links_designs = |bytes: &[u8]| solidcraft_io::read_design_link_paths_bytes(bytes).is_ok_and(|paths| !paths.is_empty());
            let Some(next) = bytes.filter(|b| !link.any && links_designs(b)).and_then(|b| solidcraft_io::read_design(&b).ok()) else { continue };
            if out.levels.len() > MAX_DESIGNS {
                return Err(too_many());
            }
            budget.take(0, chain.len() + link.name.len() + 3)?;
            let chain = if chain.is_empty() { link.name } else { format!("{chain} / {}", link.name) };
            let problem = aliased.or_else(|| (depth >= MAX_DEPTH).then(|| format!("it is more than {MAX_DEPTH} levels below this design")));
            let index = out.levels.len();
            let follow = problem.is_none();
            out.files.entry(real.clone()).or_insert(seen);
            out.levels.push(Level {
                path: real.clone(),
                backup: Backup::of(&real),
                chain,
                depth: depth + 1,
                exports: next.metadata.also_export(),
                problem,
                ..Default::default()
            });
            known.insert(real, index);
            out.levels[at].below.insert(index);
            if follow {
                queue.push_back((index, budget.linked(&next, None)?));
            }
        }
    }
    Ok(out)
}

/// Where the file at `path` really is.
fn place(path: &Path) -> PathBuf {
    real_file(path).unwrap_or_else(|| path.to_path_buf())
}

fn changed(path: &Path) -> String {
    format!("{} changed since the preview", name(path))
}

fn size(path: &Path) -> usize {
    path.as_os_str().len()
}

/// The designs below the first, each after the ones it links. Those round a loop of links are given
/// it as their problem; one whose only way round is through them is held back by them.
fn in_order(levels: &mut [Level], budget: &mut Budget) -> Result<Vec<usize>> {
    let below: Vec<Vec<usize>> = levels.iter().map(|level| level.below.iter().copied().collect()).collect();
    let (mut met, mut open) = (vec![false; below.len()], vec![false; below.len()]);
    let (mut order, mut path) = (Vec::new(), vec![(0, 0)]);
    while let Some((at, next)) = path.last_mut() {
        let at = *at;
        (met[at], open[at]) = (true, true);
        let Some(&to) = below[at].get(*next) else {
            path.pop();
            open[at] = false;
            order.push(at);
            continue;
        };
        *next += 1;
        if !met[to] {
            path.push((to, 0));
        } else if open[to] {
            let round: Vec<usize> = path.iter().map(|(n, _)| *n).skip_while(|n| *n != to).collect();
            let fine: Vec<usize> = round.iter().copied().filter(|n| levels[*n].problem.is_none()).collect();
            if !fine.is_empty() {
                // A long one is cut short: each design in it carries the text.
                let error = component_cycle_error(round.iter().take(32).chain([&to]).map(|n| levels[*n].path.clone())).to_string();
                budget.take(0, fine.len() * error.len())?;
                fine.into_iter().for_each(|n| levels[n].problem = Some(error.clone()));
            }
        }
    }
    order.retain(|n| *n != 0);
    Ok(order)
}

impl Walk {
    /// Keep what the preview of the update of `level` read: files links name, and others, as a font.
    fn keep(&mut self, level: usize, reads: &vfs::Reads, budget: &mut Budget) -> Result<()> {
        for (path, sha256) in reads {
            let path = absolute(Path::new(path));
            budget.take(0, size(&path) + 128)?;
            self.levels[level].read.insert(path.clone());
            if let Entry::Vacant(file) = self.files.entry(path) {
                // One that was not read, as one the caller may not read, is not looked up either.
                let real = if sha256.is_some() { place(file.key()) } else { file.key().clone() };
                budget.take(0, size(file.key()) + size(&real) + 64)?;
                file.insert(Seen { real, sha256: sha256.clone() });
            }
        }
        Ok(())
    }

    /// Why an update that read `reads` is not the one previewed: a file had other bytes then, or is
    /// another one now.
    fn previewed(&self, reads: Option<&vfs::Reads>) -> Option<String> {
        let Some(reads) = reads else { return Some("its update read more files than the preview".into()) };
        let same = |path: &Path, sha256: &Option<String>| {
            self.files.get(path).is_some_and(|seen| seen.sha256 == *sha256 && (sha256.is_none() || seen.real == place(path)))
        };
        let (path, _) = reads.iter().find(|(path, sha256)| !same(&absolute(Path::new(path)), sha256))?;
        Some(changed(Path::new(path)))
    }

    /// Why `level` can't be saved as previewed, whatever its update read: a file the preview read
    /// for it, or one it links, is not the same now, or its backup is not. Two links brought onto one
    /// file are read once.
    fn still(&self, level: usize) -> Option<String> {
        let level = &self.levels[level];
        let files: BTreeSet<&PathBuf> = level.read.iter().chain(level.links.iter().map(|(file, _)| file)).collect();
        let seen: Vec<_> = files.into_iter().filter_map(|path| Some((path, self.files.get(path).filter(|seen| seen.sha256.is_some())?))).collect();
        // A file that many links name is read once.
        let mut now = HashMap::new();
        let other = |(_, seen): &&(&PathBuf, &Seen)| {
            cancelled() || seen.sha256 != *now.entry(seen.real.clone()).or_insert_with(|| vfs::digest(&show(&seen.real)))
        };
        // Where they are comes last, just before the save: reading them all can take a while.
        let moved = seen.iter().find(other).or_else(|| seen.iter().find(|(path, seen)| seen.real != place(path)));
        let backup = backup_path(&level.path);
        let replaced = || (level.backup != Backup::of(&level.path)).then(|| changed(&backup));
        // The save would replace another design here that is now a link to this one or its backup.
        let linked = || {
            let old = place(&backup);
            let mut others = self.levels.iter().filter(|other| !std::ptr::eq(*other, level)).map(|other| (&other.path, place(&other.path)));
            others.find(|(_, at)| *at == level.path || *at == old).map(|(path, _)| changed(path))
        };
        moved.map(|(path, _)| changed(path)).or_else(replaced).or_else(linked)
    }

    /// Why `level` would be written though nothing it links was read in this run, one a line.
    fn reasons(&self, level: usize) -> Vec<String> {
        let own = name(&self.levels[level].path);
        let links = self.levels[level].links.iter().filter_map(|(file, state)| match state {
            State::Changed => Some(format!("{} changed since {own} read it", name(file))),
            State::Unrecorded => Some(format!("{own} has no record of what it read from {}", name(file))),
            State::Unread => Some(format!("{own} can't read {}", name(file))),
            State::Current | State::Board => None,
        });
        links.collect::<BTreeSet<_>>().into_iter().collect()
    }
}

/// Why `work`, its links updated, can't be saved: one read another file than it names, as when it
/// was brought onto another link's file for that time. A file that many links reach is read once.
fn misread(work: &Session) -> Option<String> {
    let from = work.path.as_deref();
    let mut read = BTreeSet::new();
    work.doc.links.values().filter(|link| !link.path.is_empty()).find_map(|link| {
        let kept = link.file_sha256.as_deref()?;
        let file = absolute(&resolve(from, &link.path));
        let board = link.importer.as_ref().filter(|i| i.is_kicad()).and_then(|_| solidcraft_io::kicad_board_path(&file).ok());
        let file = board.unwrap_or(file);
        let any = link.importer.is_some();
        let unread = !cancelled() && read.insert((place(&file), any, kept));
        let other = unread && file_sha256_against(&file, from, any, kept).as_deref() != Some(kept);
        (cancelled() || other).then(|| changed(&file))
    })
}

/// Reasons as one text: the first three, and how many more there are.
fn joined(mut why: Vec<String>) -> String {
    let more = why.len().saturating_sub(3);
    why.truncate(3);
    if more > 0 {
        why.push(format!("and {more} more"));
    }
    why.join("; ")
}

impl Levels {
    fn new(s: &Session, component: Option<u64>, mut budget: Budget) -> Result<Levels> {
        let mut walk = walk(s, component, &mut budget)?;
        let order = in_order(&mut walk.levels, &mut budget)?;
        let mut settings = work_session(s);
        settings.path.clone_from(&s.path);
        Ok(Levels { component, doc: s.doc.clone(), walk, budget, order, steps: Vec::new(), settings, access: access() })
    }

    /// Go through every level in order: a preview, or with `write`, after one, each design it
    /// planned is updated and saved, and the others keep what it said of them.
    fn run(&mut self, write: bool) -> Result<()> {
        let previewed = std::mem::take(&mut self.steps);
        let mut done: HashMap<usize, LevelStatus> = HashMap::new();
        let planned = previewed.iter().filter(|p| p.status == LevelStatus::Planned).count();
        let (mut nth, count) = (0, if write { planned } else { self.order.len() });
        for (n, at) in self.order.clone().into_iter().enumerate() {
            let kept = previewed.get(n).filter(|p| p.status != LevelStatus::Planned).cloned();
            let step = if let Some(kept) = kept {
                kept
            } else {
                nth += 1;
                outer_item(&name(&self.walk.levels[at].path), nth - 1, count, || self.step(at, &done, write))?
            };
            if !write {
                let lists = [&step.updated, &step.unchanged, &step.warnings].into_iter().flatten();
                self.budget.take(0, lists.chain([&step.path, &step.chain]).chain(&step.why).map(String::len).sum())?;
            }
            done.insert(at, step.status);
            self.steps.push(step);
        }
        Ok(())
    }

    fn step(&mut self, at: usize, done: &HashMap<usize, LevelStatus>, write: bool) -> Result<LevelStep> {
        use LevelStatus::{Cancelled, Failed, HeldBack, LeftOut, Planned, Saved};
        let level = &self.walk.levels[at];
        let mut step =
            LevelStep { path: show(&level.path), chain: level.chain.clone(), others: level.others, depth: level.depth, ..Default::default() };
        let names = |wanted: &[LevelStatus]| -> Vec<String> {
            let is = |n: &&usize| done.get(*n).is_some_and(|status| wanted.contains(status));
            level.below.iter().filter(is).map(|n| name(&self.walk.levels[*n].path)).collect()
        };
        let backup = backup_path(&level.path);
        let end = |mut step: LevelStep, status: LevelStatus, why: String| {
            (step.status, step.why) = (status, Some(why));
            Ok(step)
        };
        if let Some(problem) = &level.problem {
            return end(step, LeftOut, problem.clone());
        }
        let gaps = names(&[LeftOut, Failed, Cancelled, HeldBack]);
        if !gaps.is_empty() {
            return end(step, HeldBack, format!("it links {}, which was not updated", joined(gaps)));
        }
        if cancelled() {
            return end(step, Cancelled, "cancelled before it was reached".into());
        }
        let mut why = self.walk.reasons(at);
        why.extend(names(&[Planned, Saved]).iter().map(|child| format!("{child} is updated and saved first")));
        if level.links.iter().any(|(_, state)| *state == State::Board) {
            return end(step, LeftOut, "a circuit board it links changed: update its board in that design".into());
        }
        if why.is_empty() {
            return Ok(step);
        }
        let unsafe_backup = match level.backup {
            Backup::Link => Some("is a symbolic link"),
            Backup::Unread => Some("can't be read"),
            Backup::None | Backup::File(_) => None,
        };
        if let Some(why) = unsafe_backup {
            return end(step, LeftOut, format!("saving it would replace {}, which {why}: move that away first", name(&backup)));
        }
        // Where it really is: on a disk that ignores case, a file here can have its name in another.
        let replaced = place(&backup);
        if self.walk.files.values().map(|seen| &seen.real).chain([&self.walk.levels[0].path]).any(|file| *file == replaced) {
            return end(step, LeftOut, format!("saving it would replace {}, which is linked here too", name(&replaced)));
        }
        let file = step.path.clone();
        // Why it was left out as it was to be saved; and the digest of the bytes saved.
        let (mut stopped, mut saved) = (None, None);
        let mut save = |work: &mut Session| -> Result<Value> {
            #[cfg(test)]
            tests::at("check");
            let checked = self.walk.previewed(vfs::recorded().as_ref()).or_else(|| misread(work)).or_else(|| self.walk.still(at));
            stopped = checked.or_else(|| refusal(&self.settings, &file).map(str::to_string));
            if stopped.is_some() || cancelled() {
                return Err(crate::EngineError::Cancelled(ID.into()));
            }
            // Cancel stops before a save, never in one: a file that was written is said to be.
            #[cfg(test)]
            tests::at("save");
            let reply = watch(Arc::new(Progress::default()), || work.execute("file.save", &json!({"also_export": []})))?;
            saved = work.disk.as_ref().and_then(FileStamp::sha256_hex);
            Ok(reply)
        };
        let mut done = PropagateStep::new(step.path.clone(), step.depth);
        #[cfg(test)]
        tests::at(if write { "update" } else { "preview" });
        // A preview notes no more than it may keep, and the write no more than any preview.
        let reads = vfs::recording(if write { MAX_BYTES } else { self.budget.bytes }, || {
            update_parent(&self.settings, &file, &mut done, write.then_some(&mut save));
            vfs::recorded()
        });
        // A write keeps nothing more: past here files are saved, and the reply must say which.
        if !write {
            self.walk.keep(at, reads.as_ref().ok_or_else(too_many)?, &mut self.budget)?;
        }
        (step.updated, step.unchanged, step.warnings) = (done.updated, done.unchanged, done.warnings);
        if done.saved {
            for seen in self.walk.files.values_mut().filter(|seen| seen.real == Path::new(&file)) {
                // With no digest the designs above it find it changed, and are left as they are.
                seen.sha256 = Some(saved.clone().unwrap_or_default());
            }
        } else if let Some(why) = stopped.or_else(|| self.walk.previewed(reads.as_ref())).filter(|_| !cancelled()) {
            return end(step, LeftOut, why);
        } else if cancelled() {
            return end(step, Cancelled, "cancelled before it was saved".into());
        } else if let Some(error) = done.error {
            return end(step, if done.status == "failed" { Failed } else { LeftOut }, error);
        } else if write {
            return Ok(step);
        }
        let exports = &self.walk.levels[at].exports;
        if !exports.is_empty() {
            why.truncate(2);
            why.push(format!("saved without its exports to .{}; they update on its next save", exports.join(", .")));
        }
        end(step, if write { Saved } else { Planned }, joined(why))
    }
}

/// Update this design's own links, once the designs below it are saved. A failure is in the
/// reply, not the command's: files are saved by then.
fn update_this(s: &mut Session, component: Option<u64>, warnings: &mut Vec<String>) -> ThisDesign {
    #[cfg(test)]
    tests::at("this design");
    let params = component.map_or_else(|| json!({}), |c| json!({"components": [c]}));
    // As any edit, it starts past every id given out, those of an undone one too; with nothing to
    // update the design stays the one it was.
    let before = s.doc.clone();
    if before.next_id < s.issued_ids {
        s.doc_mut().next_id = s.issued_ids;
    }
    let raised = s.doc.clone();
    let reply = s.execute("component.update_links", &params).and_then(|reply| {
        warnings.extend(super::where_used::names(&reply, "warnings"));
        serde_json::from_value(reply).map_err(|e| bad(ID, e.to_string()))
    });
    if Arc::ptr_eq(&s.doc, &raised) {
        s.doc = before;
    }
    reply.unwrap_or_else(|e| {
        let failed = LinkFailure { component: component.unwrap_or(0), name: s.doc.name.clone(), error: e.to_string(), cycle: None };
        ThisDesign { failed: vec![failed], ..Default::default() }
    })
}

fn update_all_levels(s: &mut Session, p: &Value) -> Result<Value> {
    let component = match p.get("component") {
        None | Some(Value::Null) => None,
        Some(_) => Some(component_key(s, p, "component", ID)?),
    };
    if component.is_some_and(|c| !s.doc.links.contains_key(&c)) {
        return Err(bad(ID, "that component is not linked to a design"));
    }
    let dry_run = match p.get("dry_run") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad(ID, "`dry_run` must be true or false")),
    };
    let window = s.levels.take();
    let of_window = window.is_some();
    let offered = window.and_then(|run| run.0).filter(|_| !dry_run);
    // A copy's work can be thrown away, or done again on the design itself; files can't be put back.
    if !dry_run && (crate::frames::depth() > 1 || offered.is_none() && (of_window || s.on_copy)) {
        return Err(bad(ID, "a preview, a plugin or another command can't save other designs: run it by itself, or with `dry_run`"));
    }
    let mut levels = match offered {
        Some(levels) if levels.access != access() => {
            return Err(bad(ID, "the folders or servers that may be read are not those of the preview: preview again"));
        }
        Some(levels) if levels.component == component && levels.doc.links == s.doc.links && levels.settings.path == s.path => levels,
        Some(_) => return Err(bad(ID, "this design's links changed since the preview: preview again")),
        None => {
            let mut levels = Levels::new(s, component, Budget { links: MAX_TOTAL_LINKS, bytes: MAX_BYTES })?;
            levels.run(false)?;
            Box::new(levels)
        }
    };
    if !dry_run {
        levels.run(true)?;
    }
    let mut warnings: Vec<String> = levels.walk.levels[0].problem.iter().cloned().collect();
    let was_cancelled = cancelled();
    // The window updates this design itself, in its tab.
    let this_design = if dry_run || was_cancelled || of_window { ThisDesign::default() } else { update_this(s, component, &mut warnings) };
    let result = UpdateAllLevelsResult {
        dry_run,
        steps: levels.steps.clone(),
        this_design,
        saved: levels.steps.iter().filter(|step| step.status == LevelStatus::Saved).count(),
        // Cancel in this design's own update leaves it as it was.
        cancelled: cancelled(),
        warnings,
        param_warnings: Vec::new(),
    };
    if dry_run && of_window && !was_cancelled {
        s.levels = Some(WindowRun(Some(levels)));
    }
    serde_json::to_value(result).map_err(|e| bad(ID, e.to_string()))
}

#[cfg(test)]
#[path = "update_all_levels_tests.rs"]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests;
