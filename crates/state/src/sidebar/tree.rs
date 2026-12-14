use crate::Files;
use crate::Sidebar;
use crate::job::Job;
use crate::sidebar::Pick;
use crate::view::panes::Arrive;
use crate::view::panes::Click;
use crate::view::panes::focus_editor;
use model::command::Direction;
use model::command::TreeCommand;
use model::config::OpenAs;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use slotmap::SlotMap;

use crate::file::OpenFile;
use crate::job::FsOp;
use crate::project::path::{Folder, RelPath};
use crate::project::watch;
use crate::text::buffer::{Buffer, BufferId};
use crate::{Effect, State};
use model::command::Command;
use model::notice::Notice;

/// File explorer data; directories are listed lazily as they are expanded.
#[derive(Default)]
pub struct Tree {
    /// Folders expanded at least once.
    pub dirs: HashMap<Folder, Dir>,
    /// Visible rows in display order, rebuilt whenever `dirs` changes.
    pub rows: Vec<Row>,
    pub cursor: usize,
    pub selected: Vec<RelPath>,
    pub unsaved: Unsaved,
    pub marked_up: HashSet<RelPath>,
}

pub struct Dir {
    pub fold: Fold,
    pub listing: Listing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fold {
    Expanded,
    Collapsed,
}

pub enum Listing {
    Loading,
    Loaded(Vec<Entry>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    Dir,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub path: RelPath,
    pub depth: u16,
    pub kind: RowKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    File,
    Dir(Fold),
}

/// A file operation being typed in the tree's input line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeEdit {
    /// Path relative to the root; with `NewEntry::Infer` a trailing `/` creates a directory.
    Create {
        line: String,
        kind: NewEntry,
    },
    Rename {
        from: RelPath,
        line: String,
    },
    /// Proceeds only when the line reads `y`.
    Delete {
        first: Removal,
        rest: Vec<Removal>,
        line: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removal {
    pub path: RelPath,
    pub kind: EntryKind,
}

impl TreeEdit {
    pub fn line_mut(&mut self) -> &mut String {
        match self {
            TreeEdit::Create { line, .. }
            | TreeEdit::Rename { line, .. }
            | TreeEdit::Delete { line, .. } => line,
        }
    }
}

/// Directory entries sorted directories-first, then case-insensitively; `.git` is skipped.
pub fn list(root: &Path, dir: &Folder) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir.to_path(root))? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            tracing::warn!(path = ?entry.path(), "skipping non-UTF-8 name");
            continue;
        };
        match name.as_str() {
            ".git" => continue,
            _ => {}
        }
        // Symlinks are shown as what they point to.
        let kind = match std::fs::metadata(entry.path()).map(|m| m.is_dir()) {
            Ok(true) => EntryKind::Dir,
            Ok(false) | Err(_) => EntryKind::File,
        };
        entries.push(Entry { name, kind });
    }
    entries.sort_unstable_by(|a, b| {
        a.kind.cmp(&b.kind).then_with(|| {
            a.name
                .chars()
                .flat_map(char::to_lowercase)
                .cmp(b.name.chars().flat_map(char::to_lowercase))
                .then_with(|| a.name.cmp(&b.name))
        })
    });
    Ok(entries)
}

/// Recomputes `rows`, keeping the cursor on the same path when it is still visible.
pub fn rebuild(tree: &mut Tree) {
    let selected = tree.rows.get(tree.cursor).map(|row| row.path.clone());
    tree.rows.clear();
    push_rows(&tree.dirs, &Folder::Root, 0, &mut tree.rows);
    tree.cursor = match selected {
        Some(path) => match tree.rows.iter().position(|row| row.path == path) {
            Some(index) => index,
            None => tree.cursor.min(tree.rows.len().saturating_sub(1)),
        },
        None => 0,
    };
}

fn push_rows(dirs: &HashMap<Folder, Dir>, dir: &Folder, depth: u16, rows: &mut Vec<Row>) {
    let Some(Dir {
        fold: Fold::Expanded,
        listing: Listing::Loaded(entries),
    }) = dirs.get(dir)
    else {
        return;
    };
    for entry in entries {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::File => rows.push(Row {
                path,
                depth,
                kind: RowKind::File,
            }),
            EntryKind::Dir => {
                let fold = match dirs.get(path.as_str()) {
                    Some(Dir { fold, .. }) => *fold,
                    None => Fold::Collapsed,
                };
                rows.push(Row {
                    path: path.clone(),
                    depth,
                    kind: RowKind::Dir(fold),
                });
                push_rows(dirs, &Folder::Sub(path), depth + 1, rows);
            }
        }
    }
}

/// Files with unsaved edits and every directory above them, for the tree's markers.
#[derive(Default)]
pub struct Unsaved {
    /// Modified buffers as of the last sync.
    pub buffers: Vec<(BufferId, PathBuf)>,
    pub paths: HashSet<RelPath>,
}

/// Brings `unsaved` up to date; it only allocates when the set of modified buffers changed.
pub fn sync_unsaved(unsaved: &mut Unsaved, root: &Path, buffers: &SlotMap<BufferId, Buffer>) {
    let modified = buffers.iter().filter(|(_, buffer)| buffer.is_modified());
    let unchanged = modified.clone().count() == unsaved.buffers.len()
        && modified.clone().all(|(id, buffer)| {
            unsaved
                .buffers
                .iter()
                .any(|(known, path)| *known == id && *path == *buffer.file.path)
        });
    match unchanged {
        true => return,
        false => {}
    }
    unsaved.buffers.clear();
    unsaved
        .buffers
        .extend(modified.map(|(id, buffer)| (id, buffer.file.path.to_path_buf())));
    unsaved.paths.clear();
    for (_, path) in &unsaved.buffers {
        let Ok(file) = RelPath::new(root, path) else {
            continue;
        };
        // The root's empty path is no folder under it, so `parse` skips it.
        unsaved.paths.extend(
            file.ancestors()
                .filter_map(|folder| RelPath::parse(folder).ok()),
        );
        unsaved.paths.insert(file);
    }
}

/// What a create prompt makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewEntry {
    /// A file, or a directory when the name ends in `/`.
    Infer,
    Folder,
}

/// Where a tree context menu or drop applies: a row, or the root below the last row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeTarget {
    Row(usize),
    Root,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeAction {
    NewFile,
    NewFolder,
    Rename,
    Delete,
}

/// Takes a folder's listing; a folder that cannot be listed is forgotten.
pub fn listed(
    state: &mut State,
    dir: Folder,
    result: io::Result<Vec<Entry>>,
    out: &mut Vec<Effect>,
) {
    let entries = match result {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(%error, %dir, "cannot list directory");
            state.tree.dirs.remove(&dir);
            rebuild(&mut state.tree);
            return;
        }
    };
    out.push(Effect::Watch(vec![dir.to_path(state.project.root.path())]));
    // Forget expansion state of subdirectories that disappeared.
    state.tree.dirs.retain(|folder, _| match folder {
        Folder::Sub(path) if path.folder_path() == dir.as_str() => entries
            .iter()
            .any(|e| e.kind == EntryKind::Dir && e.name == path.name()),
        Folder::Sub(_) | Folder::Root => true,
    });
    match state.tree.dirs.get_mut(&dir) {
        Some(existing) => existing.listing = Listing::Loaded(entries),
        None => {
            state.tree.dirs.insert(
                dir,
                Dir {
                    fold: Fold::Collapsed,
                    listing: Listing::Loaded(entries),
                },
            );
        }
    }
    rebuild(&mut state.tree);
}

/// Opens a created file, follows a rename with buffers and folders, and reports what changed.
pub fn fs_done(state: &mut State, op: FsOp, result: io::Result<()>, out: &mut Vec<Effect>) {
    let root = state.project.root.path().to_owned();
    match result {
        Err(error) => {
            let path = match &op {
                FsOp::Create { path, .. }
                | FsOp::Remove { path, .. }
                | FsOp::Copy { to: path, .. }
                | FsOp::Write { path, .. } => path,
                FsOp::Rename { from, .. } => from,
            };
            state.notice = Some(Notice::FileOpFailed {
                path: path.to_path(&root),
                error,
            });
            return;
        }
        Ok(()) => {}
    }
    let changed = match op {
        FsOp::Create { path, kind } => {
            let changed = vec![path.to_path(&root)];
            match kind {
                EntryKind::File => {
                    crate::apply::apply(state, Command::Open(path.to_path(&root)), out);
                    crate::view::panes::focus_editor(state);
                }
                EntryKind::Dir => {}
            }
            changed
        }
        FsOp::Rename { from, to } => {
            for buffer in state.buffers.values_mut() {
                match RelPath::new(&root, &buffer.file.path).map(|rel| rel.rebased(&from, &to)) {
                    Ok(Some(moved)) => buffer.file.path = moved.to_path(&root).into(),
                    // Outside the root, or outside what moved.
                    Ok(None) | Err(_) => {}
                }
            }
            state.tree.dirs = std::mem::take(&mut state.tree.dirs)
                .into_iter()
                .map(|(folder, dir)| (folder.moved(&from, &to), dir))
                .collect();
            vec![from.to_path(&root), to.to_path(&root)]
        }
        FsOp::Remove { path, .. } => {
            state
                .tree
                .dirs
                .retain(|folder, _| !matches!(folder, Folder::Sub(dir) if dir.is_within(&path)));
            vec![path.to_path(&root)]
        }
        FsOp::Copy { to: path, .. } | FsOp::Write { path, .. } => vec![path.to_path(&root)],
    };
    rebuild(&mut state.tree);
    watch::changed(state, changed, out);
}

pub fn command(state: &mut State, command: TreeCommand, out: &mut Vec<Effect>) {
    let root = state.project.root.path().to_owned();
    let selected = state.tree.rows.get(state.tree.cursor).cloned();
    match command {
        TreeCommand::Toggle => {
            state.sidebar = match state.sidebar {
                Sidebar::Hidden | Sidebar::Files(Files::Editor) | Sidebar::Changes(_) => {
                    Sidebar::Files(Files::Tree)
                }
                Sidebar::Files(Files::Tree | Files::Edit(_)) => Sidebar::Hidden,
            };
        }
        TreeCommand::FocusEditor => focus_editor(state),
        TreeCommand::Up => {
            state.tree.selected.clear();
            state.tree.cursor = state.tree.cursor.saturating_sub(1)
        }
        TreeCommand::Down => {
            state.tree.selected.clear();
            state.tree.cursor = (state.tree.cursor + 1).min(state.tree.rows.len().saturating_sub(1))
        }
        TreeCommand::Extend(direction) => {
            let listed = &mut state.tree;
            let from = listed.cursor;
            let to = match direction {
                Direction::Forward => (from + 1).min(listed.rows.len().saturating_sub(1)),
                Direction::Backward => from.saturating_sub(1),
            };
            let (Some(left), Some(reached)) = (listed.rows.get(from), listed.rows.get(to)) else {
                return;
            };
            let (left, reached) = (left.path.clone(), reached.path.clone());
            match (left, reached) {
                (left, reached) if listed.selected.contains(&reached) => {
                    listed.selected.retain(|path| *path != left)
                }
                (left, reached) => {
                    listed
                        .selected
                        .retain(|path| *path != left && *path != reached);
                    listed.selected.extend([left, reached]);
                }
            }
            listed.cursor = to;
        }
        TreeCommand::Open => match selected {
            None => {}
            Some(row) => match row.kind {
                RowKind::File => {
                    let open = state.tab_config.open_from_tree;
                    let path = row.path.to_path(&root);
                    crate::apply::open(state, path, Arrive::AsIs, None, open, out);
                    focus_editor(state);
                }
                RowKind::Dir(Fold::Expanded) => {
                    if let Some(dir) = state.tree.dirs.get_mut(row.path.as_str()) {
                        dir.fold = Fold::Collapsed;
                    }
                    rebuild(&mut state.tree);
                }
                RowKind::Dir(Fold::Collapsed) => {
                    match state.tree.dirs.get_mut(row.path.as_str()) {
                        Some(dir) => dir.fold = Fold::Expanded,
                        None => {
                            state.tree.dirs.insert(
                                Folder::Sub(row.path.clone()),
                                Dir {
                                    fold: Fold::Expanded,
                                    listing: Listing::Loading,
                                },
                            );
                            out.push(Effect::Job(Job::ListDir {
                                root,
                                dir: Folder::Sub(row.path),
                            }));
                        }
                    }
                    rebuild(&mut state.tree);
                }
            },
        },
        TreeCommand::Close => match selected {
            None => {}
            Some(row) => match row.kind {
                RowKind::Dir(Fold::Expanded) => {
                    if let Some(dir) = state.tree.dirs.get_mut(row.path.as_str()) {
                        dir.fold = Fold::Collapsed;
                    }
                    rebuild(&mut state.tree);
                }
                // A top-level row has no folder row to move to.
                RowKind::File | RowKind::Dir(Fold::Collapsed) => {
                    let folder = row.path.folder_path();
                    match state
                        .tree
                        .rows
                        .iter()
                        .position(|r| r.path.as_str() == folder)
                    {
                        Some(index) => state.tree.cursor = index,
                        None => {}
                    }
                }
            },
        },
        TreeCommand::Create => {
            begin_create(state, row_dir(selected.as_ref()).as_str(), NewEntry::Infer)
        }
        TreeCommand::CreateFolder => {
            begin_create(state, row_dir(selected.as_ref()).as_str(), NewEntry::Folder)
        }
        TreeCommand::Rename => match selected {
            Some(row) => {
                state.sidebar = Sidebar::Files(Files::Edit(TreeEdit::Rename {
                    line: row.path.name().to_owned(),
                    from: row.path,
                }))
            }
            None => {}
        },
        TreeCommand::Delete => {
            let tree = &state.tree;
            let removal = |row: &Row| Removal {
                path: row.path.clone(),
                kind: match row.kind {
                    RowKind::File => EntryKind::File,
                    RowKind::Dir(_) => EntryKind::Dir,
                },
            };
            let within_picked_dir = |row: &Row| {
                (tree.rows.iter()).any(|outer| {
                    matches!(outer.kind, RowKind::Dir(_))
                        && outer.path != row.path
                        && tree.selected.contains(&outer.path)
                        && row.path.is_within(&outer.path)
                })
            };
            let removals: Vec<Removal> = match selected {
                Some(row) if tree.selected.contains(&row.path) => (tree.rows.iter())
                    .filter(|row| tree.selected.contains(&row.path) && !within_picked_dir(row))
                    .map(removal)
                    .collect(),
                Some(row) => vec![removal(&row)],
                None => Vec::new(),
            };
            let mut removals = removals.into_iter();
            match removals.next() {
                Some(first) => {
                    state.sidebar = Sidebar::Files(Files::Edit(TreeEdit::Delete {
                        first,
                        rest: removals.collect(),
                        line: String::new(),
                    }))
                }
                None => {}
            }
        }
        TreeCommand::EditInsert(c) => match &mut state.sidebar {
            Sidebar::Files(Files::Edit(edit)) => edit.line_mut().push(c),
            Sidebar::Hidden | Sidebar::Files(Files::Editor | Files::Tree) | Sidebar::Changes(_) => {
            }
        },
        TreeCommand::EditBackspace => match &mut state.sidebar {
            Sidebar::Files(Files::Edit(edit)) => {
                edit.line_mut().pop();
            }
            Sidebar::Hidden | Sidebar::Files(Files::Editor | Files::Tree) | Sidebar::Changes(_) => {
            }
        },
        TreeCommand::EditCancel => match state.sidebar {
            Sidebar::Files(Files::Edit(_)) => state.sidebar = Sidebar::Files(Files::Tree),
            Sidebar::Hidden | Sidebar::Files(Files::Editor | Files::Tree) | Sidebar::Changes(_) => {
            }
        },
        TreeCommand::EditSubmit => {
            let edit = match std::mem::replace(&mut state.sidebar, Sidebar::Files(Files::Tree)) {
                Sidebar::Files(Files::Edit(edit)) => edit,
                other @ (Sidebar::Hidden
                | Sidebar::Files(Files::Editor | Files::Tree)
                | Sidebar::Changes(_)) => return state.sidebar = other,
            };
            let op = match edit {
                TreeEdit::Create { line, kind } => {
                    let kind = match (kind, line.ends_with('/')) {
                        (NewEntry::Folder, _) | (NewEntry::Infer, true) => EntryKind::Dir,
                        (NewEntry::Infer, false) => EntryKind::File,
                    };
                    match RelPath::parse(line.trim_end_matches('/')) {
                        Ok(path) => FsOp::Create { path, kind },
                        Err(_) => {
                            state.notice = Some(Notice::InvalidPath { input: line });
                            return;
                        }
                    }
                }
                TreeEdit::Rename { from, line } => {
                    match RelPath::parse(from.folder().join(line.trim_end_matches('/')).as_str()) {
                        Ok(to) if to == from => return,
                        Ok(to) => FsOp::Rename { from, to },
                        Err(_) => {
                            state.notice = Some(Notice::InvalidPath { input: line });
                            return;
                        }
                    }
                }
                TreeEdit::Delete { first, rest, line } => match line.as_str() {
                    "y" => {
                        state.tree.selected.clear();
                        let removed = std::iter::once(first).chain(rest);
                        out.extend(removed.map(|Removal { path, kind }| {
                            Effect::Job(Job::Fs {
                                root: root.clone(),
                                op: FsOp::Remove { path, kind },
                            })
                        }));
                        return;
                    }
                    _ => {
                        state.notice = Some(Notice::DeleteNotConfirmed);
                        return;
                    }
                },
            };
            out.push(Effect::Job(Job::Fs { root, op }));
        }
    }
}

pub fn click_tree(
    state: &mut State,
    index: usize,
    click: Click,
    pick: Pick,
    out: &mut Vec<Effect>,
) {
    let Some(kind) = state.tree.rows.get(index).map(|row| row.kind) else {
        return;
    };
    state.sidebar = Sidebar::Files(Files::Tree);
    let listed = &mut state.tree;
    match pick {
        Pick::Only => listed.selected.clear(),
        Pick::Toggle => {
            let clicked = listed.rows[index].path.clone();
            match (listed.rows.get(listed.cursor), listed.selected.as_slice()) {
                (Some(at), []) => listed.selected.push(at.path.clone()),
                (Some(_) | None, _) => {}
            }
            match listed.selected.iter().position(|path| *path == clicked) {
                Some(at) => drop(listed.selected.remove(at)),
                None => listed.selected.push(clicked),
            }
            listed.cursor = index;
            return;
        }
        Pick::Extend => {
            let from = listed.cursor.min(listed.rows.len().saturating_sub(1));
            listed.selected = listed.rows[from.min(index)..=from.max(index)]
                .iter()
                .map(|row| row.path.clone())
                .collect();
            return;
        }
    }
    state.tree.cursor = index;
    match (click, kind) {
        (_, RowKind::Dir(_)) | (Click::Single, RowKind::File) => {
            command(state, TreeCommand::Open, out)
        }
        (Click::Double, RowKind::File) => {
            let path = state.tree.rows[index]
                .path
                .to_path(state.project.root.path());
            crate::apply::open(state, path, Arrive::AsIs, None, OpenAs::Permanent, out);
            focus_editor(state);
        }
    }
}

fn row_dir(row: Option<&Row>) -> Folder {
    match row {
        Some(row) => match row.kind {
            RowKind::Dir(_) => Folder::Sub(row.path.clone()),
            RowKind::File => row.path.folder(),
        },
        None => Folder::Root,
    }
}

fn begin_create(state: &mut State, dir: &str, kind: NewEntry) {
    let line = match dir.is_empty() {
        true => String::new(),
        false => format!("{dir}/"),
    };
    state.sidebar = Sidebar::Files(Files::Edit(TreeEdit::Create { line, kind }));
}

pub fn tree_action(
    state: &mut State,
    target: TreeTarget,
    action: TreeAction,
    out: &mut Vec<Effect>,
) {
    state.sidebar = Sidebar::Files(Files::Tree);
    let listed = &mut state.tree;
    let row = match target {
        TreeTarget::Row(index) => listed.rows.get(index),
        TreeTarget::Root => None,
    };
    match row {
        Some(row) if listed.selected.contains(&row.path) => {}
        Some(_) | None => listed.selected.clear(),
    }
    match target {
        TreeTarget::Row(index) if index < listed.rows.len() => listed.cursor = index,
        TreeTarget::Row(_) | TreeTarget::Root => {}
    }
    match (target, action) {
        (TreeTarget::Root, TreeAction::NewFile) => begin_create(state, "", NewEntry::Infer),
        (TreeTarget::Root, TreeAction::NewFolder) => begin_create(state, "", NewEntry::Folder),
        (TreeTarget::Root, TreeAction::Rename | TreeAction::Delete) => {}
        (TreeTarget::Row(_), TreeAction::NewFile) => command(state, TreeCommand::Create, out),
        (TreeTarget::Row(_), TreeAction::NewFolder) => {
            command(state, TreeCommand::CreateFolder, out)
        }
        (TreeTarget::Row(_), TreeAction::Rename) => command(state, TreeCommand::Rename, out),
        (TreeTarget::Row(_), TreeAction::Delete) => command(state, TreeCommand::Delete, out),
    }
}

pub fn move_entry(state: &mut State, from: RelPath, onto: TreeTarget, out: &mut Vec<Effect>) {
    let row = match onto {
        TreeTarget::Row(index) => state.tree.rows.get(index),
        TreeTarget::Root => None,
    };
    let dir = row_dir(row);
    let to = dir.join(from.name());
    match dir {
        Folder::Sub(dir) if dir.is_within(&from) => state.notice = Some(Notice::MoveIntoItself),
        Folder::Root | Folder::Sub(_) if to == from => {}
        Folder::Root | Folder::Sub(_) => out.push(Effect::Job(Job::Fs {
            root: state.project.root.path().to_owned(),
            op: FsOp::Rename { from, to },
        })),
    }
}
