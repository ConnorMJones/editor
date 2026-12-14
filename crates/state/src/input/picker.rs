use crate::apply::apply;
use crate::drawing::InkTabs;
use crate::file::Opened;
use crate::file::Target;
use crate::insert;
use crate::insert::ImageFrom;
use crate::job::Job;
use crate::project::Project;
use crate::project::backlinks;
use crate::project::backlinks::Build;
use crate::project::files::FileIndex;
use crate::project::files::Indexed;
use crate::project::path::TextKind;
use crate::reading::Landing;
use crate::reading::Notes;
use crate::reading::Reader;
use crate::reading::Viewing;
use crate::view::layout::Pane;
use crate::view::layout::TabPane;
use crate::view::layout::Tick;
use crate::view::panes::Arrive;
use crate::view::panes::focus_editor;
use crate::view::panes::show;
use crate::view::tab::Tab;
use model::config::OpenAs;
use model::typeset::LineColumn;
use std::cmp::Reverse;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use helix_core::regex::bytes::{Regex, RegexBuilder};
use model::command::{
    Command, Cycle, Direction, ExportAs, HunkOp, HunkTarget, PickerCommand, PickerKind,
    ReadingCommand, Shown, Take, TreeCommand, WindowCommand,
};
use model::picture::Encoding;
use model::window::{Axis, Side};
use nucleo::pattern::{CaseMatching, Normalization, Pattern};
use nucleo::{Matcher, Utf32Str};

use library::{Annotation, Comment, Highlight, LibraryError, Lost, Place, Quote, SearchHit};
use model::notice::Notice;

use crate::reading::{ReaderId, ReaderKind};

use crate::project::path::RelPath;
use crate::text::buffer::{BufferId, TextDoc};
use crate::{Effect, Overlay, State};

pub const MAX_HITS: usize = 10_000;
pub const MAX_LINE: usize = 240;

pub struct Picker {
    pub query: String,
    pub items: Items,
    /// Indices into `items`, best first.
    pub matches: Vec<u32>,
    pub cursor: usize,
    /// Scratch for ranking: (score, haystack length, index).
    pub scored: Vec<(Reverse<u32>, u32, u32)>,
    pub previews: Previews,
}

pub enum Items {
    Files(Arc<Vec<RelPath>>),
    /// The project's image files.
    Images(Vec<RelPath>),
    /// Display label per buffer, relative to the root where possible.
    Buffers(Vec<(BufferId, String)>),
    Commands,
    Grep(Grep),
    Backlinks(Referrers),
    Outline(Outline),
    Notebook(Notebook),
    Annotations(AnnotationSearch),
}

pub struct Outline {
    pub file: ReaderId,
    pub entries: Vec<OutlineEntry>,
}

pub struct OutlineEntry {
    pub title: String,
    pub depth: usize,
    pub at: Option<Place>,
}

pub struct Notebook {
    pub file: ReaderId,
    pub entries: Vec<(Annotation, String)>,
}

pub struct AnnotationSearch {
    pub search: Search,
    pub hits: Vec<(SearchHit, String)>,
}

pub struct Grep {
    pub generation: u64,
    pub search: Search,
    pub hits: Vec<Hit>,
}

pub struct Referrers {
    pub note: RelPath,
    pub search: Search,
    pub hits: Vec<Hit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Search {
    Idle,
    Running,
    Done,
    Truncated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: RelPath,
    /// Zero-based.
    pub line: u32,
    /// Zero-based character offset within the line.
    pub column: u32,
    pub text: String,
}

impl Items {
    pub fn kind(&self) -> PickerKind {
        match self {
            Items::Files(_) => PickerKind::Files,
            Items::Images(_) => PickerKind::Images,
            Items::Buffers(_) => PickerKind::Buffers,
            Items::Commands => PickerKind::Commands,
            Items::Grep(_) => PickerKind::Grep,
            Items::Backlinks(_) => PickerKind::Backlinks,
            Items::Outline(_) => PickerKind::Outline,
            Items::Notebook(_) => PickerKind::Notebook,
            Items::Annotations(_) => PickerKind::Annotations,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Items::Files(files) => files.len(),
            Items::Images(images) => images.len(),
            Items::Buffers(buffers) => buffers.len(),
            Items::Commands => PALETTE.len(),
            Items::Grep(grep) => grep.hits.len(),
            Items::Backlinks(referrers) => referrers.hits.len(),
            Items::Outline(outline) => outline.entries.len(),
            Items::Notebook(notebook) => notebook.entries.len(),
            Items::Annotations(found) => found.hits.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn label(&self, index: u32) -> &str {
        let index = index as usize;
        match self {
            Items::Files(files) => files[index].as_str(),
            Items::Images(images) => images[index].as_str(),
            Items::Buffers(buffers) => &buffers[index].1,
            Items::Commands => PALETTE[index].0,
            Items::Grep(grep) => &grep.hits[index].text,
            Items::Backlinks(referrers) => referrers.hits[index].path.as_str(),
            Items::Outline(outline) => &outline.entries[index].title,
            Items::Notebook(notebook) => &notebook.entries[index].1,
            Items::Annotations(found) => &found.hits[index].1,
        }
    }
}

impl Picker {
    pub fn new(items: Items) -> Picker {
        let matches = (0..items.len() as u32).collect();
        Picker {
            query: String::new(),
            items,
            matches,
            cursor: 0,
            scored: Vec::new(),
            previews: Previews::default(),
        }
    }
}

pub fn filter(picker: &mut Picker, matcher: &mut Matcher, narrowing: Narrowing) {
    matcher.config = nucleo::Config::DEFAULT;
    match picker.items.kind() {
        PickerKind::Files | PickerKind::Images | PickerKind::Backlinks => {
            matcher.config.set_match_paths()
        }
        PickerKind::Buffers
        | PickerKind::Commands
        | PickerKind::Grep
        | PickerKind::Outline
        | PickerKind::Notebook
        | PickerKind::Annotations => {}
    }
    picker.cursor = 0;
    match picker.query.is_empty() {
        true => {
            picker.matches.clear();
            picker.matches.extend(0..picker.items.len() as u32);
            return;
        }
        false => {}
    }
    let pattern = Pattern::parse(&picker.query, CaseMatching::Smart, Normalization::Smart);
    let mut chars = Vec::new();
    picker.scored.clear();
    let mut score = |index: u32| {
        let label = picker.items.label(index);
        pattern
            .score(Utf32Str::new(label, &mut chars), matcher)
            .map(|score| (Reverse(score), label.len() as u32, index))
    };
    match narrowing {
        Narrowing::FromMatches => picker
            .scored
            .extend(picker.matches.iter().filter_map(|&i| score(i))),
        Narrowing::All => picker
            .scored
            .extend((0..picker.items.len() as u32).filter_map(score)),
    }
    picker.scored.sort_unstable();
    picker.matches.clear();
    picker
        .matches
        .extend(picker.scored.iter().map(|&(_, _, index)| index));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Narrowing {
    FromMatches,
    All,
}

impl Narrowing {
    pub fn between(previous: &str, next: &str) -> Narrowing {
        match next.starts_with(previous) && !next.contains('!') && !previous.is_empty() {
            true => Narrowing::FromMatches,
            false => Narrowing::All,
        }
    }
}

pub fn grep_regex(query: &str) -> Regex {
    let insensitive = !query.chars().any(char::is_uppercase);
    RegexBuilder::new(query)
        .case_insensitive(insensitive)
        .build()
        .or_else(|_| {
            RegexBuilder::new(&helix_core::regex::escape(query))
                .case_insensitive(insensitive)
                .build()
        })
        .expect("escaped pattern is valid")
}

pub fn grep(
    root: &Path,
    files: &[RelPath],
    regex: &Regex,
    generation: u64,
    current: &AtomicU64,
) -> (Vec<Hit>, Search) {
    let mut hits = Vec::new();
    let mut bytes = Vec::new();
    for file in files {
        match current.load(Ordering::Relaxed) == generation {
            true => {}
            false => return (hits, Search::Done),
        }
        bytes.clear();
        let read = std::fs::File::open(file.to_path(root))
            .and_then(|mut f| std::io::Read::read_to_end(&mut f, &mut bytes));
        match read {
            Ok(_) => {}
            Err(_) => continue,
        }
        // Binary files are skipped, as ripgrep does by default.
        match bytes[..bytes.len().min(8192)].contains(&0) {
            true => continue,
            false => {}
        }
        let mut line = 0u32;
        let mut scanned = 0usize;
        let mut start = 0usize;
        let mut reported = usize::MAX;
        for found in regex.find_iter(&bytes) {
            for (offset, &byte) in bytes[scanned..found.start()].iter().enumerate() {
                match byte {
                    b'\n' => {
                        line += 1;
                        start = scanned + offset + 1;
                    }
                    _ => {}
                }
            }
            scanned = found.start();
            // One hit per line.
            match start == reported {
                true => continue,
                false => reported = start,
            }
            let end = bytes[found.start()..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |i| found.start() + i);
            let text = String::from_utf8_lossy(&bytes[start..end]);
            let column = String::from_utf8_lossy(&bytes[start..found.start()])
                .chars()
                .count() as u32;
            hits.push(Hit {
                path: file.clone(),
                line,
                column,
                text: line_text(&text),
            });
            match hits.len() >= MAX_HITS {
                true => return (hits, Search::Truncated),
                false => {}
            }
        }
    }
    (hits, Search::Done)
}

/// Commands listed by the `space ?` palette.
pub static PALETTE: &[(&str, Command)] = &[
    ("write", Command::Write),
    ("write-all", Command::WriteAll),
    ("write-quit", Command::WriteQuit),
    ("quit", Command::Quit),
    ("quit!", Command::ForceQuit),
    ("buffer-close", Command::CloseBuffer),
    ("buffer-close!", Command::ForceCloseBuffer),
    ("buffer-next", Command::CycleBuffer(Cycle::Next)),
    ("buffer-previous", Command::CycleBuffer(Cycle::Previous)),
    ("vsplit", Command::Window(WindowCommand::Split(Axis::Row))),
    (
        "hsplit",
        Command::Window(WindowCommand::Split(Axis::Column)),
    ),
    ("window-next", Command::Window(WindowCommand::FocusNext)),
    (
        "window-left",
        Command::Window(WindowCommand::Focus(Side::Left)),
    ),
    (
        "window-down",
        Command::Window(WindowCommand::Focus(Side::Down)),
    ),
    ("window-up", Command::Window(WindowCommand::Focus(Side::Up))),
    (
        "window-right",
        Command::Window(WindowCommand::Focus(Side::Right)),
    ),
    ("window-close", Command::Window(WindowCommand::Close)),
    ("window-only", Command::Window(WindowCommand::Only)),
    ("file-explorer", Command::Tree(TreeCommand::Toggle)),
    (
        "file-picker",
        Command::Picker(PickerCommand::Open(PickerKind::Files)),
    ),
    (
        "image-picker",
        Command::Picker(PickerCommand::Open(PickerKind::Images)),
    ),
    ("paste-image", Command::PasteImage),
    (
        "buffer-picker",
        Command::Picker(PickerCommand::Open(PickerKind::Buffers)),
    ),
    (
        "global-search",
        Command::Picker(PickerCommand::Open(PickerKind::Grep)),
    ),
    ("goto-next-change", Command::GotoHunk(HunkTarget::Next)),
    ("goto-prev-change", Command::GotoHunk(HunkTarget::Previous)),
    ("stage-hunk", Command::Hunk(HunkOp::Stage)),
    ("unstage-hunk", Command::Hunk(HunkOp::Unstage)),
    ("revert-hunk", Command::Hunk(HunkOp::Revert)),
    ("undo", Command::Undo),
    ("redo", Command::Redo),
    (
        "goto-next-conflict",
        Command::GotoConflict(Direction::Forward),
    ),
    (
        "goto-prev-conflict",
        Command::GotoConflict(Direction::Backward),
    ),
    ("conflict-ours", Command::Resolve(Take::Ours)),
    ("conflict-theirs", Command::Resolve(Take::Theirs)),
    ("conflict-both", Command::Resolve(Take::Both)),
    ("conflict-base", Command::Resolve(Take::Base)),
    ("diff-toggle", Command::ToggleMode(Shown::Diff)),
    ("split-toggle", Command::ToggleMode(Shown::Split)),
    ("render-toggle", Command::ToggleMode(Shown::Render)),
    ("mode-next", Command::CycleMode(Direction::Forward)),
    ("export-pdf", Command::Export(ExportAs::Pdf)),
    (
        "outline",
        Command::Picker(PickerCommand::Open(PickerKind::Outline)),
    ),
    (
        "export-notes",
        Command::Reading(ReadingCommand::ExportNotes),
    ),
    ("export-svg", Command::Export(ExportAs::Svg)),
    ("export-png", Command::Export(ExportAs::Png)),
    (
        "backlinks",
        Command::Picker(PickerCommand::Open(PickerKind::Backlinks)),
    ),
];

/// Previews kept per picker; loads beyond this evict the oldest.
pub const PREVIEW_SLOTS: usize = 8;
/// Larger files are not previewed, as in helix.
pub const MAX_PREVIEW_BYTES: u64 = 10 * 1024 * 1024;

pub struct Previews {
    pub slots: [Option<(RelPath, Preview)>; PREVIEW_SLOTS],
    /// Slot the next load replaces.
    pub next: usize,
}

impl Default for Previews {
    fn default() -> Previews {
        Previews {
            slots: [const { None }; PREVIEW_SLOTS],
            next: 0,
        }
    }
}

impl Previews {
    pub fn get(&self, path: &RelPath) -> Option<&Preview> {
        self.slots.iter().find_map(|slot| match slot {
            Some((cached, preview)) if cached == path => Some(preview),
            Some(_) | None => None,
        })
    }
}

pub enum Preview {
    Loading,
    Text(TextDoc),
    Binary,
    TooLarge,
    Failed(io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewSource<'a> {
    Buffer(BufferId),
    File { path: &'a RelPath, line: usize },
}

pub fn preview_source(picker: &Picker) -> Option<PreviewSource<'_>> {
    let &index = picker.matches.get(picker.cursor)?;
    let index = index as usize;
    match &picker.items {
        Items::Files(files) => Some(PreviewSource::File {
            path: &files[index],
            line: 0,
        }),
        Items::Buffers(buffers) => Some(PreviewSource::Buffer(buffers[index].0)),
        // Images have no text to preview.
        Items::Images(_) => None,
        Items::Grep(Grep { hits, .. }) | Items::Backlinks(Referrers { hits, .. }) => {
            hits.get(index).map(|hit| PreviewSource::File {
                path: &hit.path,
                line: hit.line as usize,
            })
        }
        Items::Commands | Items::Outline(_) | Items::Notebook(_) | Items::Annotations(_) => None,
    }
}

pub fn previewed(state: &mut State, path: RelPath, preview: Preview) {
    match &mut state.overlay {
        Overlay::Picker(picker) => {
            let waiting = picker.previews.slots.iter_mut().find(|slot| match slot {
                Some((cached, Preview::Loading)) => *cached == path,
                Some(_) | None => false,
            });
            match waiting {
                Some(slot) => *slot = Some((path, preview)),
                None => {}
            }
        }
        Overlay::None | Overlay::Prompt(_) | Overlay::Confirm(_) => {}
    }
}

pub fn grepped(
    state: &mut State,
    generation: u64,
    hits: Vec<Hit>,
    search: Search,
    out: &mut Vec<Effect>,
) {
    match &mut state.overlay {
        Overlay::Picker(picker) => match &mut picker.items {
            Items::Grep(grep) if grep.generation == generation => {
                grep.hits = hits;
                grep.search = search;
                picker.matches.clear();
                picker.matches.extend(0..grep.hits.len() as u32);
                picker.cursor = 0;
            }
            Items::Grep(_)
            | Items::Files(_)
            | Items::Images(_)
            | Items::Buffers(_)
            | Items::Commands
            | Items::Backlinks(_)
            | Items::Outline(_)
            | Items::Notebook(_)
            | Items::Annotations(_) => {}
        },
        Overlay::None | Overlay::Prompt(_) | Overlay::Confirm(_) => {}
    }
    request_preview(state, out);
}

pub fn annotations_found(
    state: &mut State,
    typed: String,
    result: Result<Vec<SearchHit>, LibraryError>,
) {
    let hits = match result {
        Ok(hits) => hits,
        Err(error) => {
            return state.notice = Some(Notice::LibraryFailed {
                reason: error.to_string(),
            });
        }
    };
    match &mut state.overlay {
        Overlay::Picker(picker) if picker.query == typed => match &mut picker.items {
            Items::Annotations(found) => {
                found.search = match hits.len() {
                    library::MOST_HITS.. => Search::Truncated,
                    _ => Search::Done,
                };
                found.hits = (hits.into_iter())
                    .map(|hit| {
                        let kind = ReaderKind::of(std::path::Path::new(hit.path.as_str()));
                        let label =
                            format!("{}  {}", hit.path.as_str(), label(&hit.annotation, kind));
                        (hit, label)
                    })
                    .collect();
                picker.matches.clear();
                picker.matches.extend(0..found.hits.len() as u32);
                picker.cursor = 0;
            }
            Items::Files(_)
            | Items::Images(_)
            | Items::Buffers(_)
            | Items::Commands
            | Items::Grep(_)
            | Items::Backlinks(_)
            | Items::Outline(_)
            | Items::Notebook(_) => {}
        },
        Overlay::Picker(_) | Overlay::None | Overlay::Prompt(_) | Overlay::Confirm(_) => {}
    }
}

pub fn line_text(text: &str) -> String {
    text.trim().chars().take(MAX_LINE).collect()
}

pub fn label(annotation: &Annotation, file: ReaderKind) -> String {
    let page = match file {
        ReaderKind::Pdf => format!("p. {}", annotation.place().part.0 + 1),
        ReaderKind::Book => format!("ch. {}", annotation.place().part.0 + 1),
    };
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let quoted = |quote: &Quote, comment: &Option<Comment>| {
        let comment = comment.as_ref().map_or(String::new(), |comment| {
            format!("  \u{2014} {}", one_line(&comment.line()))
        });
        format!("\u{201c}{}\u{201d}{comment}", one_line(quote.exact()))
    };
    match annotation {
        Annotation::Highlight(Highlight { quote, comment, .. }) => {
            format!("{page}  {}", quoted(quote, comment))
        }
        Annotation::Lost(Lost { quote, comment, .. }) => {
            format!("{page} (lost)  {}", quoted(quote, comment))
        }
        Annotation::Bookmark(_) => format!("{page}  bookmark"),
    }
}

pub fn images(files: &[RelPath]) -> Vec<RelPath> {
    (files.iter())
        .filter(|file| Encoding::of_path(std::path::Path::new(file.as_str())).is_some())
        .cloned()
        .collect()
}

pub fn command(state: &mut State, command: PickerCommand, out: &mut Vec<Effect>) {
    let State {
        overlay,
        matcher,
        grep,
        project,
        library,
        ..
    } = state;
    match (command, overlay) {
        (PickerCommand::Open(kind), _) => {
            let items = match kind {
                PickerKind::Files => Items::Files(match &state.project.index {
                    FileIndex::Ready(Indexed { files, .. }) => files.clone(),
                    FileIndex::Loading { .. } => Arc::new(Vec::new()),
                }),
                PickerKind::Buffers => {
                    let mut recent: Vec<(Tick, BufferId)> = state
                        .buffers
                        .keys()
                        .map(|id| {
                            let used = (state.layout.panes().values())
                                .flat_map(Pane::items)
                                .filter(|item| item.tab.opened() == Opened::Text(id))
                                .map(|item| item.used)
                                .max()
                                .unwrap_or_default();
                            (used, id)
                        })
                        .collect();
                    recent.sort_unstable_by_key(|&(used, _)| std::cmp::Reverse(used));
                    Items::Buffers(
                        recent
                            .into_iter()
                            .map(|(_, id)| {
                                (id, state.project.root.label(&state.buffers[id].file.path))
                            })
                            .collect(),
                    )
                }
                PickerKind::Images => Items::Images(match &state.project.index {
                    FileIndex::Ready(Indexed { files, .. }) => images(files),
                    FileIndex::Loading { .. } => Vec::new(),
                }),
                PickerKind::Grep => Items::Grep(Grep {
                    generation: state.grep.load(Ordering::Relaxed),
                    search: Search::Idle,
                    hits: Vec::new(),
                }),
                PickerKind::Commands => Items::Commands,
                PickerKind::Outline => {
                    let entries: Vec<OutlineEntry> = match state.layout.focused().active() {
                        Some(Tab::Ink(InkTabs::Pdf(tab))) => {
                            (state.pdfs[tab.file()].document().outline().into_iter())
                                .map(|heading| OutlineEntry {
                                    title: heading.title,
                                    depth: heading.depth,
                                    at: heading.page.map(|page| library::Place {
                                        part: library::Part(page),
                                        char: 0,
                                    }),
                                })
                                .collect()
                        }
                        Some(Tab::Book(tab)) => {
                            let book = &state.books[tab.file()];
                            (book.contents.iter())
                                .map(|entry| OutlineEntry {
                                    title: entry.title.clone(),
                                    depth: entry.depth,
                                    at: Some(book.flow.place_of(book.flow.item(&entry.at))),
                                })
                                .collect()
                        }
                        Some(Tab::Ink(_) | Tab::Text(_) | Tab::Image(_) | Tab::JsonCanvas(_))
                        | None => {
                            return state.notice = Some(Notice::NotReading);
                        }
                    };
                    let file = (state.layout.focused().active()).and_then(ReaderId::of);
                    match (file, entries.as_slice()) {
                        (Some(file), [_, ..]) => Items::Outline(Outline { file, entries }),
                        (Some(_), []) | (None, _) => {
                            return state.notice = Some(Notice::NoOutline);
                        }
                    }
                }
                PickerKind::Notebook => {
                    let Some(file) = (state.layout.focused().active()).and_then(ReaderId::of)
                    else {
                        return state.notice = Some(Notice::NotReading);
                    };
                    let notes = file.notes(&state.pdfs, &state.books);
                    let listed = match notes.ok_or(Notice::NotReading).and_then(Notes::listed) {
                        Ok(listed) => listed,
                        Err(refused) => return state.notice = Some(refused),
                    };
                    let entries: Vec<_> = (listed.notebook.in_reading_order().into_iter())
                        .map(|annotation| {
                            let label = label(&annotation, file.kind());
                            (annotation, label)
                        })
                        .collect();
                    match entries.as_slice() {
                        [] => return state.notice = Some(Notice::NoAnnotations),
                        [_, ..] => Items::Notebook(Notebook { file, entries }),
                    }
                }
                PickerKind::Annotations => Items::Annotations(AnnotationSearch {
                    search: Search::Idle,
                    hits: Vec::new(),
                }),
                PickerKind::Backlinks => {
                    let Some(buffer) = (state.layout.focused().active_text())
                        .map(|view| &state.buffers[view.buffer()])
                    else {
                        return state.notice = Some(Notice::NoBuffer);
                    };
                    let path = buffer.file.path.to_path_buf();
                    let note = match (buffer.kind, RelPath::new(state.project.root.path(), &path)) {
                        (TextKind::Markdown, Ok(note)) => note,
                        (
                            TextKind::Markdown | TextKind::Typst | TextKind::Latex | TextKind::Code,
                            _,
                        ) => {
                            return state.notice = Some(Notice::NotANote { path });
                        }
                    };
                    backlinks::ensure(state, out);
                    let State {
                        project: Project { index, root, .. },
                        buffers,
                        documents,
                        ..
                    } = state;
                    let (search, hits) = match index {
                        FileIndex::Ready(indexed) => {
                            backlinks::sync_buffers(
                                &mut indexed.backlinks,
                                root.path(),
                                buffers,
                                documents,
                                out,
                            );
                            match indexed.backlinks.build {
                                Build::Ready => (Search::Done, backlinks::hits(indexed, &note)),
                                Build::Unbuilt | Build::Building { .. } => {
                                    (Search::Running, Vec::new())
                                }
                            }
                        }
                        FileIndex::Loading { .. } => (Search::Running, Vec::new()),
                    };
                    Items::Backlinks(Referrers { note, search, hits })
                }
            };
            state.overlay = Overlay::Picker(Picker::new(items));
        }
        (PickerCommand::Cancel, overlay) => *overlay = Overlay::None,
        (PickerCommand::Submit, overlay) => match std::mem::replace(overlay, Overlay::None) {
            Overlay::Picker(picker) => submit(state, picker, out),
            overlay @ (Overlay::None | Overlay::Prompt(_) | Overlay::Confirm(_)) => {
                state.overlay = overlay
            }
        },
        (PickerCommand::Insert(c), Overlay::Picker(picker)) => edit_query(
            picker,
            matcher,
            grep,
            project,
            library,
            |query| query.push(c),
            out,
        ),
        (PickerCommand::Backspace, Overlay::Picker(picker)) => edit_query(
            picker,
            matcher,
            grep,
            project,
            library,
            |query| {
                query.pop();
            },
            out,
        ),
        (PickerCommand::Next, Overlay::Picker(picker)) => move_cursor(picker, Cycle::Next),
        (PickerCommand::Previous, Overlay::Picker(picker)) => move_cursor(picker, Cycle::Previous),
        (
            PickerCommand::Insert(_)
            | PickerCommand::Backspace
            | PickerCommand::Next
            | PickerCommand::Previous,
            Overlay::None | Overlay::Prompt(_) | Overlay::Confirm(_),
        ) => {}
    }
    request_preview(state, out);
}

fn submit(state: &mut State, picker: Picker, out: &mut Vec<Effect>) {
    let Some(&index) = picker.matches.get(picker.cursor) else {
        return;
    };
    let index = index as usize;
    match picker.items {
        Items::Files(files) => {
            let path = PathBuf::from(files[index].as_str());
            let open = state.tab_config.open_from_picker;
            crate::apply::open(state, path, Arrive::AsIs, None, open, out);
            focus_editor(state);
        }
        Items::Images(images) => {
            let path = images[index].to_path(state.project.root.path());
            focus_editor(state);
            match (ImageFrom::file(path), insert::into_focused(state, None)) {
                (Ok(image), Ok(into)) => insert::insert(state, into, image, out),
                (Err(notice), _) | (_, Err(notice)) => state.notice = Some(notice),
            }
        }
        Items::Buffers(buffers) => {
            let focus = state.layout.focus();
            let buffer = buffers[index].0;
            show(
                state,
                focus,
                Opened::Text(buffer),
                Arrive::AsIs,
                OpenAs::Permanent,
            );
            focus_editor(state);
        }
        Items::Grep(Grep { hits, .. }) | Items::Backlinks(Referrers { hits, .. }) => {
            let hit = &hits[index];
            let open = state.tab_config.open_from_picker;
            crate::apply::open(
                state,
                PathBuf::from(hit.path.as_str()),
                Arrive::AsIs,
                Some(Target::Position(LineColumn {
                    line: hit.line as usize,
                    column: hit.column as usize,
                })),
                open,
                out,
            );
            focus_editor(state);
        }
        Items::Commands => apply(state, PALETTE[index].1.clone(), out),
        Items::Outline(outline) => {
            let State {
                layout,
                pdfs,
                books,
                notice,
                ..
            } = state;
            let shown =
                (layout.focused_mut().active_mut()).and_then(|tab| Viewing::of(tab, pdfs, books));
            match (shown, outline.entries[index].at) {
                (Some((file, mut viewing)), Some(at)) if file == outline.file => viewing.show(at),
                (Some((file, _)), None) if file == outline.file => {
                    *notice = Some(Notice::NothingToFollow)
                }
                (Some(_), _) | (None, _) => {}
            }
            focus_editor(state);
        }
        Items::Notebook(mut notebook) => {
            let State {
                layout,
                pdfs,
                books,
                ..
            } = state;
            let reader =
                (layout.focused_mut().active_mut()).map(|tab| Reader::of(tab, pdfs, books));
            match reader {
                Some(Ok(mut reader)) if reader.id == notebook.file => {
                    let (annotation, _) = notebook.entries.swap_remove(index);
                    reader.show(annotation)
                }
                Some(Ok(_) | Err(_)) | None => {}
            }
            focus_editor(state);
        }
        Items::Annotations(found) => {
            let (hit, _) = &found.hits[index];
            let path = state.library.path_of(&hit.path);
            let open = state.tab_config.open_from_picker;
            let to = Some(Target::Reader(Landing::Annotation(hit.annotation.id())));
            crate::apply::open(state, path, Arrive::AsIs, to, open, out);
            focus_editor(state);
        }
    }
}

fn move_cursor(picker: &mut Picker, cycle: Cycle) {
    let count = picker.matches.len().max(1);
    picker.cursor = match cycle {
        Cycle::Next => (picker.cursor + 1) % count,
        Cycle::Previous => (picker.cursor + count - 1) % count,
    };
}

fn edit_query(
    picker: &mut Picker,
    matcher: &mut Matcher,
    current: &Arc<AtomicU64>,
    project: &Project,
    library: &library::Library,
    edit: impl FnOnce(&mut String),
    out: &mut Vec<Effect>,
) {
    let previous = picker.query.clone();
    edit(&mut picker.query);
    match &mut picker.items {
        Items::Grep(grep) => {
            let generation = current.fetch_add(1, Ordering::Relaxed) + 1;
            grep.generation = generation;
            grep.hits.clear();
            picker.matches.clear();
            picker.cursor = 0;
            let files = match (&project.index, picker.query.is_empty()) {
                (FileIndex::Ready(Indexed { files, .. }), false) => files.clone(),
                (FileIndex::Ready(_), true) | (FileIndex::Loading { .. }, _) => {
                    grep.search = Search::Idle;
                    return;
                }
            };
            grep.search = Search::Running;
            out.push(Effect::Job(Job::Grep {
                root: project.root.path().to_owned(),
                files,
                regex: grep_regex(&picker.query),
                generation,
                current: current.clone(),
            }));
        }
        Items::Annotations(found) => {
            found.hits.clear();
            picker.matches.clear();
            picker.cursor = 0;
            found.search = match library::SearchQuery::new(&picker.query) {
                Some(query) => {
                    out.push(Effect::Job(Job::SearchAnnotations {
                        library: library.clone(),
                        query,
                        typed: picker.query.clone(),
                    }));
                    Search::Running
                }
                None => Search::Idle,
            };
        }
        Items::Files(_)
        | Items::Images(_)
        | Items::Buffers(_)
        | Items::Commands
        | Items::Backlinks(_)
        | Items::Outline(_)
        | Items::Notebook(_) => {
            let narrowing = Narrowing::between(&previous, &picker.query);
            filter(picker, matcher, narrowing);
        }
    }
}

pub fn request_preview(state: &mut State, out: &mut Vec<Effect>) {
    let Overlay::Picker(open) = &mut state.overlay else {
        return;
    };
    let path = match preview_source(open) {
        Some(PreviewSource::File { path, .. }) => path.clone(),
        Some(PreviewSource::Buffer(_)) | None => return,
    };
    let full = path.to_path(state.project.root.path());
    let buffered = state
        .buffers
        .values()
        .any(|buffer| *buffer.file.path == full);
    match (buffered, open.previews.get(&path)) {
        (true, _) | (false, Some(_)) => {}
        (false, None) => {
            let slot = open.previews.next;
            open.previews.slots[slot] = Some((path.clone(), Preview::Loading));
            open.previews.next = (slot + 1) % PREVIEW_SLOTS;
            out.push(Effect::Job(Job::Preview {
                root: state.project.root.path().to_owned(),
                path,
                languages: state.languages.clone(),
            }));
        }
    }
}

pub fn click_picker(state: &mut State, index: usize, out: &mut Vec<Effect>) {
    match std::mem::replace(&mut state.overlay, Overlay::None) {
        Overlay::Picker(mut picker) if index < picker.matches.len() => {
            picker.cursor = index;
            submit(state, picker, out)
        }
        overlay @ (Overlay::Picker(_)
        | Overlay::None
        | Overlay::Prompt(_)
        | Overlay::Confirm(_)) => state.overlay = overlay,
    }
}
