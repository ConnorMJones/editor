//! The Changes sidebar: grouped rows of the repository's changes.
use crate::sidebar::Pick;
use crate::view::panes::Click;

use std::path::PathBuf;

use model::command::{ChangesCommand, Direction, FileOp};
use model::config::OpenAs;
use model::git::{Group, WhenEmpty};
use model::notice::Notice;

use crate::git::Changed;
use crate::git::stage::{Staging, file_op, stage_files};
use crate::project::path::RelPath;
use crate::sidebar::tree::Fold;
use crate::view::panes;
use crate::{Effect, Focus, Sidebar, State};

/// Entries of each sidebar group in `changes`, which is sorted by group.
pub fn groups(changes: &[Changed]) -> [(Group, std::ops::Range<usize>); 3] {
    let mut start = 0;
    [Group::Conflicts, Group::Staged, Group::Changes].map(|group| {
        let end =
            start + changes[start..].partition_point(|changed| changed.entry.group() == group);
        let range = start..end;
        start = end;
        (group, range)
    })
}

/// A row of the Changes sidebar: a group header, or entry `Entry(i)` of the snapshot's changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListRow {
    Header {
        group: Group,
        count: usize,
        fold: Fold,
    },
    Entry(usize),
}

pub struct ChangesList {
    pub cursor: Option<ListCursor>,
    /// Per `Group`, whether the sidebar shows its entries.
    pub folds: [Fold; Group::COUNT],
    pub selected: Vec<EntryKey>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryKey {
    pub group: Group,
    pub path: RelPath,
}

impl EntryKey {
    pub fn of(changed: &Changed) -> EntryKey {
        EntryKey {
            group: changed.entry.group(),
            path: changed.path.clone(),
        }
    }

    pub fn is(&self, changed: &Changed) -> bool {
        self.group == changed.entry.group() && self.path == changed.path
    }
}

/// What the Changes sidebar cursor rests on, by value so it survives refreshes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListCursor {
    Header(Group),
    Entry { group: Group, path: RelPath },
}

impl ListCursor {
    pub fn on(changed: &Changed) -> ListCursor {
        ListCursor::Entry {
            group: changed.entry.group(),
            path: changed.path.clone(),
        }
    }
}

/// Sidebar rows a group takes: its header, plus its entries unless collapsed.
fn group_rows(group: Group, entries: &std::ops::Range<usize>, fold: Fold) -> usize {
    match (entries.len(), group.when_empty(), fold) {
        (0, WhenEmpty::Hidden, _) => 0,
        (0, WhenEmpty::Listed, _) => 1,
        (count, _, Fold::Expanded) => 1 + count,
        (_, _, Fold::Collapsed) => 1,
    }
}

/// Rows of the Changes sidebar: a header per listed group plus the entries of expanded ones.
pub fn list_len(changes: &[Changed], folds: &[Fold; Group::COUNT]) -> usize {
    groups(changes)
        .iter()
        .map(|(group, entries)| group_rows(*group, entries, folds[*group as usize]))
        .sum()
}

/// The rows `list_len` counts, in order.
pub fn rows(
    changes: &[Changed],
    folds: &[Fold; Group::COUNT],
) -> impl Iterator<Item = ListRow> + use<> {
    let folds = *folds;
    groups(changes)
        .into_iter()
        .flat_map(move |(group, entries)| {
            let fold = folds[group as usize];
            let header = match (entries.len(), group.when_empty()) {
                (0, WhenEmpty::Hidden) => None,
                (count, _) => Some(ListRow::Header { group, count, fold }),
            };
            let shown = match fold {
                Fold::Expanded => entries,
                Fold::Collapsed => entries.end..entries.end,
            };
            header.into_iter().chain(shown.map(ListRow::Entry))
        })
}

/// An entry of a collapsed group shows as its header, a vanished entry as the row in its place.
pub fn cursor_row(
    changes: &[Changed],
    folds: &[Fold; Group::COUNT],
    cursor: Option<&ListCursor>,
) -> Option<usize> {
    let last = list_len(changes, folds).checked_sub(1)?;
    let groups = groups(changes);
    let header = |group: Group| -> usize {
        groups
            .iter()
            .take_while(|(other, _)| *other != group)
            .map(|(other, entries)| group_rows(*other, entries, folds[*other as usize]))
            .sum()
    };
    let entry = |index: usize| {
        let group = changes[index].entry.group();
        match folds[group as usize] {
            Fold::Collapsed => header(group),
            Fold::Expanded => header(group) + 1 + index - groups[group as usize].1.start,
        }
    };
    let row = match (cursor, changes.len()) {
        (Some(ListCursor::Header(group)), _) => header(*group),
        // With no entries, the cursor rests on the first header.
        (Some(ListCursor::Entry { .. }) | None, 0) => 0,
        (Some(ListCursor::Entry { group, path }), count) => {
            match changes.binary_search_by(|changed| changed.key().cmp(&(*group, path))) {
                Ok(index) | Err(index) => entry(index.min(count - 1)),
            }
        }
        // Nothing selected yet starts on the first file.
        (None, _) => entry(0),
    };
    Some(row.min(last))
}

pub fn cursor_at(
    changes: &[Changed],
    folds: &[Fold; Group::COUNT],
    row: usize,
) -> Option<ListCursor> {
    match rows(changes, folds).nth(row)? {
        ListRow::Header { group, .. } => Some(ListCursor::Header(group)),
        ListRow::Entry(index) => Some(ListCursor::on(&changes[index])),
    }
}

/// Opens entry `index` in the focused pane: its diff, or its text when it has conflicts.
pub fn open_entry(state: &mut State, index: usize, open: OpenAs, out: &mut Vec<Effect>) {
    let Some(changed) = state.project.git.changes().get(index).cloned() else {
        return;
    };
    let path = changed.path.to_path(state.project.root.path());
    state.changes.cursor = Some(ListCursor::on(&changed));
    crate::apply::open(state, path, changed.arrive(), None, open, out);
}

pub fn list(state: &mut State, command: ChangesCommand, out: &mut Vec<Effect>) {
    let folds = state.changes.folds;
    let changes = state.project.git.changes();
    let at = cursor_row(changes, &folds, state.changes.cursor.as_ref());
    let row = at.and_then(|at| rows(changes, &folds).nth(at));
    let root = state.project.root.path();
    // Paths a file operation applies to: the entry, or every entry of a header's group.
    let paths = |row: ListRow| -> Vec<PathBuf> {
        let range = match row {
            ListRow::Header { group, .. } => groups(changes)[group as usize].1.clone(),
            ListRow::Entry(index) => index..index + 1,
        };
        changes[range]
            .iter()
            .map(|changed| changed.path.to_path(root))
            .collect()
    };
    let selected: Vec<PathBuf> = (changes.iter())
        .filter(|changed| state.changes.selected.iter().any(|key| key.is(changed)))
        .map(|changed| changed.path.to_path(root))
        .collect();
    let targets = |row: ListRow| match row {
        ListRow::Entry(index)
            if (state.changes.selected.iter()).any(|key| key.is(&changes[index])) =>
        {
            selected
        }
        row => paths(row),
    };
    match (command, at, row) {
        (ChangesCommand::Toggle, ..) => {
            state.sidebar = match state.sidebar {
                Sidebar::Hidden | Sidebar::Files(_) | Sidebar::Changes(Focus::Editor) => {
                    Sidebar::Changes(Focus::Sidebar)
                }
                Sidebar::Changes(Focus::Sidebar) => Sidebar::Hidden,
            }
        }
        (ChangesCommand::FocusEditor, ..) => panes::focus_editor(state),
        (ChangesCommand::Up, Some(at), _) => {
            state.changes.selected.clear();
            state.changes.cursor = cursor_at(changes, &folds, at.saturating_sub(1))
        }
        (ChangesCommand::Down, Some(at), _) => {
            state.changes.selected.clear();
            let last = list_len(changes, &folds).saturating_sub(1);
            state.changes.cursor = cursor_at(changes, &folds, (at + 1).min(last))
        }
        (ChangesCommand::Up | ChangesCommand::Down | ChangesCommand::Extend(_), None, _) => {}
        (ChangesCommand::Extend(direction), Some(at), _) => {
            let to = match direction {
                Direction::Forward => (at + 1).min(list_len(changes, &folds).saturating_sub(1)),
                Direction::Backward => at.saturating_sub(1),
            };
            let entry = |row: usize| match rows(changes, &folds).nth(row)? {
                ListRow::Entry(index) => Some(EntryKey::of(&changes[index])),
                ListRow::Header { .. } => None,
            };
            let selected = &mut state.changes.selected;
            match (entry(at), entry(to)) {
                (left, Some(reached)) if selected.contains(&reached) => {
                    selected.retain(|key| Some(key) != left.as_ref())
                }
                (left, Some(reached)) => {
                    selected.retain(|key| Some(key) != left.as_ref() && *key != reached);
                    selected.extend(left.into_iter().chain([reached]));
                }
                (_, None) => {}
            }
            state.changes.cursor = cursor_at(changes, &folds, to);
        }
        (ChangesCommand::Open, _, Some(ListRow::Header { group, fold, .. })) => {
            state.changes.folds[group as usize] = match fold {
                Fold::Expanded => Fold::Collapsed,
                Fold::Collapsed => Fold::Expanded,
            };
            state.changes.cursor = Some(ListCursor::Header(group));
        }
        (ChangesCommand::Open, _, Some(ListRow::Entry(index))) => {
            open_entry(state, index, OpenAs::Preview, out)
        }
        (ChangesCommand::Collapse, _, Some(ListRow::Header { group, .. })) => {
            state.changes.folds[group as usize] = Fold::Collapsed
        }
        (ChangesCommand::Collapse, _, Some(ListRow::Entry(index))) => {
            state.changes.cursor = Some(ListCursor::Header(changes[index].entry.group()))
        }
        (ChangesCommand::Stage, _, Some(row)) => {
            let paths = targets(row);
            state.changes.selected.clear();
            stage_files(state, paths, Staging::Stage, out)
        }
        (ChangesCommand::Unstage, _, Some(row)) => {
            let paths = targets(row);
            state.changes.selected.clear();
            stage_files(state, paths, Staging::Unstage, out)
        }
        (ChangesCommand::Discard, _, Some(ListRow::Header { .. })) => {
            state.notice = Some(Notice::DiscardGroup)
        }
        (ChangesCommand::Discard, _, Some(ListRow::Entry(index))) => {
            match targets(ListRow::Entry(index)).as_slice() {
                [path] => file_op(state, FileOp::Discard(path.clone()), out),
                _ => state.notice = Some(Notice::DiscardGroup),
            }
        }
        (
            ChangesCommand::Open
            | ChangesCommand::Collapse
            | ChangesCommand::Stage
            | ChangesCommand::Unstage
            | ChangesCommand::Discard,
            _,
            None,
        ) => state.notice = Some(Notice::NoChangedFiles),
    }
}

pub fn click_changes(
    state: &mut State,
    row: usize,
    click: Click,
    pick: Pick,
    out: &mut Vec<Effect>,
) {
    let changes = state.project.git.changes();
    let folds = &state.changes.folds;
    state.sidebar = Sidebar::Changes(Focus::Sidebar);
    match (rows(changes, folds).nth(row), pick) {
        (Some(ListRow::Header { .. }), _) => {
            state.changes.cursor = cursor_at(changes, folds, row);
            list(state, ChangesCommand::Open, out);
        }
        (Some(ListRow::Entry(index)), Pick::Only) => {
            let open = match click {
                Click::Single => OpenAs::Preview,
                Click::Double => OpenAs::Permanent,
            };
            state.changes.selected.clear();
            open_entry(state, index, open, out);
        }
        (Some(ListRow::Entry(index)), Pick::Toggle) => {
            let key = EntryKey::of(&changes[index]);
            let list = &mut state.changes;
            match (&list.cursor, list.selected.as_slice()) {
                (Some(ListCursor::Entry { group, path }), []) => list.selected.push(EntryKey {
                    group: *group,
                    path: path.clone(),
                }),
                (Some(_) | None, _) => {}
            }
            match list.selected.iter().position(|picked| *picked == key) {
                Some(at) => drop(list.selected.remove(at)),
                None => list.selected.push(key),
            }
            list.cursor = Some(ListCursor::on(&changes[index]));
        }
        (Some(ListRow::Entry(_)), Pick::Extend) => {
            let anchor = cursor_row(changes, folds, state.changes.cursor.as_ref());
            let from = anchor.unwrap_or(row);
            let selected = rows(changes, folds)
                .skip(from.min(row))
                .take(from.abs_diff(row) + 1)
                .filter_map(|list_row| match list_row {
                    ListRow::Entry(index) => Some(EntryKey::of(&changes[index])),
                    ListRow::Header { .. } => None,
                })
                .collect();
            state.changes.selected = selected;
        }
        (None, _) => {}
    }
}

pub fn changes_action(
    state: &mut State,
    row: usize,
    command: ChangesCommand,
    out: &mut Vec<Effect>,
) {
    let changes = state.project.git.changes();
    state.changes.cursor = cursor_at(changes, &state.changes.folds, row);
    list(state, command, out);
}
