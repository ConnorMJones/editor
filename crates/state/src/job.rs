use std::fs::File;
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::SystemTime;

use git2::Oid;
use helix_core::regex::RegexBuilder;
use helix_core::regex::bytes::Regex;
use helix_core::syntax::HighlighterError;
use helix_core::syntax::Loader;
use helix_core::{Language, Rope, Syntax};
use ink::doc::{Board, PageSize, Paged};
use ink::format::FormatError;
use ink::text::Fonts;
use model::command::Dirs;
use model::picture::Encoding;
use model::sheet::Stack;

use crate::book::{self, BookError, BookId, BookRead};
use crate::drawing::embed::{self, Destination};
use crate::drawing::{BoardId, PagedId, PdfId, PdfRead};
use crate::export::ExportFailed;
use crate::file::{Disk, Opened, ReadId, Writable};
use crate::git::diff::{Base, BaseRead, Lines, Outcome, Stamp};
use crate::git::{self, IndexError, IndexOp, RepoPath};
use crate::input::picker::{self, Hit, Preview, Search};
use crate::json_canvas::{self, JsonCanvasId, JsonCanvasRead};
use crate::literature::ExportNotesError;
use crate::project::files::{self, Rescan, Walked};
use crate::project::path::{FileKind, TextKind};
use crate::project::path::{Folder, RelPath};
use crate::reading::ReaderId;
use crate::render::flow::ImagePlace;
use crate::render::markdown::LocalImage;
use crate::sidebar::tree::{self, Entry, EntryKind};
use crate::text::buffer::{BufferId, TextDoc};
use crate::text::highlight;
use crate::viewer::{self, ImageId, ProbeError, Probed};
use crate::{
    Effect, State, apply, git::stage, git::track, project::backlinks, render::figures,
    render::typst,
};
use library::{
    Change, DocumentId, FastHash, Library, LibraryError, Markup, Part, Place, SearchHit,
    SearchQuery, TextSpan, Texts,
};
use model::history::Revision;
use model::notice::Notice;
use reader::pdf::{Document, PdfError, TextClaim};

pub const TEX_SOURCE_LIMIT: u64 = 8 << 20;

// Blocking work run off the UI thread.
pub enum Job {
    Open {
        read: ReadId,
        path: PathBuf,
        root: PathBuf,
        languages: Arc<Loader>,
        fonts: Fonts,
        library: Library,
    },
    Write {
        path: PathBuf,
        saving: Saving,
        data: Data,
        dirs: Dirs,
    },
    Export {
        path: PathBuf,
        bytes: Vec<u8>,
    },
    ExportDrawing {
        export: ::export::Export,
        fonts: Fonts,
        path: PathBuf,
    },
    PdfText(TextClaim),
    ExportNotes {
        note: PathBuf,
        section: String,
    },
    Find {
        file: ReaderId,
        texts: Arc<dyn Texts>,
        query: String,
    },
    Annotate {
        library: Library,
        file: ReaderId,
        document: DocumentId,
        change: Change,
    },
    SearchAnnotations {
        library: Library,
        query: SearchQuery,
        typed: String,
    },
    KeepPlace {
        library: Library,
        document: DocumentId,
        at: Place,
    },
    WritePdf(PdfWrite),
    Rewritten {
        library: Library,
        document: DocumentId,
        written: Arc<Document>,
        markup: Markup,
    },
    MarkedUp {
        library: Library,
        root: PathBuf,
    },

    Index {
        root: PathBuf,
    },
    ListDir {
        root: PathBuf,
        dir: Folder,
    },
    Rescan {
        root: PathBuf,
        paths: Vec<RelPath>,
    },
    GitStatus {
        root: PathBuf,
    },
    Reload {
        file: Reload,
        path: PathBuf,
        when: ReloadIf,
        policy: ReloadPolicy,
    },
    Fs {
        root: PathBuf,
        op: FsOp,
    },
    Grep {
        root: PathBuf,
        files: Arc<Vec<RelPath>>,
        regex: Regex,
        generation: u64,
        current: Arc<AtomicU64>,
    },
    /// Reads an image whole to place in a drawing.
    Embed {
        path: PathBuf,
        encoding: Encoding,
        into: Destination,
    },
    /// Reads the size of an image a document shows.
    Probe(LocalImage),
    JsonCanvasFiles {
        file: JsonCanvasId,
        wanted: Vec<(jsoncanvas::NodeId, PathBuf)>,
    },
    Preview {
        root: PathBuf,
        path: RelPath,
        languages: Arc<Loader>,
    },
    /// Reads the outgoing links of notes for the backlinks index.
    TexSources {
        root: PathBuf,
        files: Vec<RelPath>,
    },
    Links {
        root: PathBuf,
        paths: Vec<RelPath>,
        stamp: u64,
    },

    /// Reads a buffer's HEAD and index blobs, skipping sides still at `known`.
    DiffBase {
        buffer: BufferId,
        git_dir: PathBuf,
        path: RepoPath,
        known: [Option<Oid>; 2],
    },
    /// Diffs a snapshot of the buffer against both bases; `lines` comes back in the result.
    Diff {
        buffer: BufferId,
        stamp: Stamp,
        head: Base,
        index: Base,
        text: Rope,
        lines: Box<Lines>,
    },
    GitIndex {
        git_dir: PathBuf,
        op: IndexOp,
    },
    Parse {
        buffer: BufferId,
        version: u64,
        text: Rope,
        language: Language,
        languages: Arc<Loader>,
    },
    /// Builds the highlighted HEAD copy a diff view shows on its left.
    ParseHead {
        buffer: BufferId,
        oid: Oid,
        text: Rope,
        /// Picks the language.
        path: PathBuf,
        languages: Arc<Loader>,
    },
}

/// What a reload does to a buffer with unsaved edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadPolicy {
    /// Disk changes noticed by the watcher only flag a modified buffer.
    KeepEdits,
    /// `:reload` replaces the text, as an undoable change.
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnChange {
    Replace,
    Flag,
}

impl ReloadPolicy {
    /// What a change on disk does to a file with `unsaved` edits.
    pub fn on_change(self, unsaved: bool) -> OnChange {
        match (self, unsaved) {
            (ReloadPolicy::KeepEdits, true) => OnChange::Flag,
            (ReloadPolicy::KeepEdits, false) | (ReloadPolicy::Discard, _) => OnChange::Replace,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsOp {
    Create {
        path: RelPath,
        kind: EntryKind,
    },
    Rename {
        from: RelPath,
        to: RelPath,
    },
    Remove {
        path: RelPath,
        kind: EntryKind,
    },
    /// A file from anywhere copied to a new file in the project.
    Copy {
        from: PathBuf,
        to: RelPath,
    },
    /// A new file in the project holding `bytes`.
    Write {
        path: RelPath,
        bytes: Arc<[u8]>,
    },
}

pub enum JobResult {
    Opened {
        read: ReadId,
        result: OpenRead,
    },
    Written {
        path: PathBuf,
        result: Result<(Wrote, Written), (Writable, WriteError)>,
    },
    Exported {
        path: PathBuf,
        result: Result<usize, ExportFailed>,
    },
    PdfText {
        page: usize,
        result: Result<(), PdfError>,
    },
    Found {
        file: ReaderId,
        query: String,
        hits: Vec<TextSpan>,
    },
    NotesExported {
        note: PathBuf,
        result: Result<usize, ExportNotesError>,
    },
    Annotated {
        file: ReaderId,
        document: DocumentId,
        change: Change,
        result: Result<(), LibraryError>,
    },
    PlaceKept(Result<(), LibraryError>),
    Rewritten(Result<(), LibraryError>),
    MarkedUp(Result<Vec<PathBuf>, LibraryError>),
    AnnotationsFound {
        typed: String,
        result: Result<Vec<SearchHit>, LibraryError>,
    },
    Typeset(typst::Done),
    Latex(crate::render::latex::Done),

    Indexed(Walked),
    Listed {
        dir: Folder,
        result: io::Result<Vec<Entry>>,
    },
    Rescanned(Rescan),
    Git(Result<Option<git::Found>, git2::Error>),
    Reloaded {
        read: Reloaded,
        policy: ReloadPolicy,
    },
    Fs {
        op: FsOp,
        result: io::Result<()>,
    },
    Grepped {
        generation: u64,
        hits: Vec<Hit>,
        search: Search,
    },
    Embedded {
        path: PathBuf,
        into: Destination,
        read: Result<embed::Read, ProbeError>,
    },
    JsonCanvasFiles {
        file: JsonCanvasId,
        files: Vec<(jsoncanvas::NodeId, json_canvas::Embedded)>,
    },
    Probed {
        image: LocalImage,
        result: Result<Probed, ProbeError>,
    },
    Previewed {
        path: RelPath,
        preview: Preview,
    },
    Linked {
        stamp: u64,
        reads: Vec<(RelPath, backlinks::Read)>,
    },
    TexSources(Vec<(PathBuf, model::latex::sources::TexFile)>),

    /// `path` is where the buffer was in the repository when the read started.
    Bases {
        buffer: BufferId,
        path: RepoPath,
        result: Result<[BaseRead; 2], git2::Error>,
    },
    Diffed {
        buffer: BufferId,
        stamp: Stamp,
        lines: Box<Lines>,
        outcome: Outcome,
    },
    GitIndexed {
        op: IndexOp,
        result: Result<(), IndexError>,
    },
    Parsed {
        buffer: BufferId,
        version: u64,
        result: Result<Syntax, HighlighterError>,
    },
    HeadParsed {
        buffer: BufferId,
        oid: Oid,
        doc: TextDoc,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadIf {
    ChangedSince(SystemTime),
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Written {
    pub bytes: usize,
    pub mtime: SystemTime,
}

/// What a write saves, at the revision it was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saving {
    Text {
        buffer: BufferId,
        revision: usize,
    },
    Paged {
        file: PagedId,
        revision: Revision,
    },
    Board {
        file: BoardId,
        revision: Revision,
    },
    JsonCanvas {
        file: JsonCanvasId,
        revision: Revision,
    },
}

impl Saving {
    pub fn writable(self) -> Writable {
        match self {
            Saving::Text { buffer, .. } => Writable::Text(buffer),
            Saving::Paged { file, .. } => Writable::Paged(file),
            Saving::Board { file, .. } => Writable::Board(file),
            Saving::JsonCanvas { file, .. } => Writable::JsonCanvas(file),
        }
    }
}

// What a finished write saved. A PDF also carries the file it reopened.
pub enum Wrote {
    File(Saving),
    Pdf {
        file: PdfId,
        revision: Revision,
        how: PdfWriting,
        on_disk: Arc<Document>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error(transparent)]
    File(#[from] io::Error),
    #[error(transparent)]
    Pdf(#[from] PdfWriteError),
}

impl Wrote {
    pub fn opened(&self) -> Opened {
        match self {
            Wrote::File(saving) => saving.writable().into(),
            Wrote::Pdf { file, .. } => Opened::Pdf(*file),
        }
    }
}

/// What a write puts in the file.
pub struct PdfWrite {
    pub path: PathBuf,
    pub file: PdfId,
    pub revision: Revision,
    pub on_disk: Arc<Document>,
    pub ink: Paged,
    pub fonts: Fonts,
    pub how: PdfWriting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfWriting {
    Save,
    Flatten,
}

#[derive(Debug, thiserror::Error)]
pub enum PdfWriteError {
    #[error(transparent)]
    Markup(#[from] export::markup::MarkupError),
    #[error(transparent)]
    Write(#[from] io::Error),
    #[error("the written PDF can't be read back: {0}")]
    Reopen(#[from] PdfError),
}

pub enum Data {
    Text(Rope),
    Bytes(Vec<u8>),
}

pub enum OpenRead {
    Text {
        kind: TextKind,
        doc: TextDoc,
        disk: Disk,
    },
    Paged {
        drawing: Paged,
        disk: Disk,
    },
    Board {
        drawing: Board,
        disk: Disk,
    },
    Pdf {
        read: PdfRead,
        disk: Disk,
    },
    Image {
        encoding: Encoding,
        stack: Stack,
        modified: SystemTime,
    },
    Book {
        read: BookRead,
        disk: Disk,
    },
    JsonCanvas {
        read: JsonCanvasRead,
        disk: Disk,
    },
    NotUtf8,
    NotAFile,
    Failed(io::Error),
    Unreadable(Unreadable),
}

#[derive(Debug, thiserror::Error)]
pub enum Unreadable {
    #[error(transparent)]
    Drawing(#[from] FormatError),
    #[error(transparent)]
    Image(#[from] ProbeError),
    #[error(transparent)]
    Pdf(#[from] PdfError),
    #[error(transparent)]
    Markup(#[from] export::markup::MarkupError),
    #[error(transparent)]
    Book(#[from] BookError),
    #[error(transparent)]
    JsonCanvas(#[from] jsoncanvas::JsonCanvasError),
}

#[derive(Clone, Debug)]
pub enum Reload {
    Text(BufferId),
    Paged(PagedId, Fonts),
    Board(BoardId, Fonts),
    Pdf(PdfId, Library, Fonts),
    Image(ImageId, Encoding),
    Book(BookId, Library),
    JsonCanvas(JsonCanvasId, PathBuf),
}

pub enum Reloaded {
    Text(BufferId, DiskRead<Rope, NotUtf8>),
    Paged(PagedId, DiskRead<Paged, FormatError>),
    Board(BoardId, DiskRead<Board, FormatError>),
    Pdf(PdfId, DiskRead<PdfRead, Unreadable>),
    Image(ImageId, DiskRead<PageSize, ProbeError>),
    Book(BookId, DiskRead<BookRead, BookError>),
    JsonCanvas(
        JsonCanvasId,
        DiskRead<JsonCanvasRead, jsoncanvas::JsonCanvasError>,
    ),
}

pub enum DiskRead<T, E> {
    Changed { content: T, mtime: SystemTime },
    Unreadable(E),
    Missed(Missed),
}

pub enum Missed {
    Unchanged,
    Missing,
    Failed(io::Error),
}

pub struct NotUtf8;

fn read_again<B, T, E>(
    path: &Path,
    when: ReloadIf,
    open: impl FnOnce(&Path) -> io::Result<B>,
    parse: impl FnOnce(B) -> Result<T, E>,
) -> DiskRead<T, E> {
    match modified(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => DiskRead::Missed(Missed::Missing),
        Err(error) => DiskRead::Missed(Missed::Failed(error)),
        Ok(now) => match when {
            ReloadIf::ChangedSince(known) if now == known => DiskRead::Missed(Missed::Unchanged),
            ReloadIf::ChangedSince(_) | ReloadIf::Always => match open(path) {
                Ok(opened) => match parse(opened) {
                    Ok(content) => DiskRead::Changed {
                        content,
                        mtime: now,
                    },
                    Err(error) => DiskRead::Unreadable(error),
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    DiskRead::Missed(Missed::Missing)
                }
                Err(error) => DiskRead::Missed(Missed::Failed(error)),
            },
        },
    }
}

fn modified(path: &Path) -> io::Result<SystemTime> {
    std::fs::metadata(path)?.modified()
}

pub fn run(job: Job) -> JobResult {
    let kind = match &job {
        Job::Open { .. } => "open",
        Job::Write { .. } => "write",
        Job::Export { .. } => "export",
        Job::ExportDrawing { .. } => "export drawing",
        Job::PdfText(_) => "pdf text",
        Job::Find { .. } => "find",
        Job::ExportNotes { .. } => "export notes",
        Job::Annotate { .. } => "annotate",
        Job::SearchAnnotations { .. } => "search annotations",
        Job::KeepPlace { .. } => "keep place",
        Job::WritePdf(_) => "write pdf",
        Job::Rewritten { .. } => "rewritten",
        Job::MarkedUp { .. } => "marked up",
        Job::Index { .. } => "index",
        Job::ListDir { .. } => "list dir",
        Job::Rescan { .. } => "rescan",
        Job::GitStatus { .. } => "git status",
        Job::Reload { .. } => "reload",
        Job::Fs { .. } => "fs",
        Job::Grep { .. } => "grep",
        Job::Embed { .. } => "embed",
        Job::Probe { .. } => "probe",
        Job::JsonCanvasFiles { .. } => "canvas files",
        Job::Preview { .. } => "preview",
        Job::Links { .. } => "links",
        Job::TexSources { .. } => "tex sources",
        Job::DiffBase { .. } => "diff base",
        Job::Diff { .. } => "diff",
        Job::GitIndex { .. } => "git index",
        Job::Parse { .. } => "parse",
        Job::ParseHead { .. } => "parse head",
    };
    let _span = tracing::info_span!("job", kind).entered();
    match job {
        Job::Open {
            read,
            path,
            root,
            languages,
            fonts,
            library,
        } => JobResult::Opened {
            read,
            result: read_file(&path, &root, &languages, &fonts, &library),
        },
        Job::Write {
            path,
            saving,
            data,
            dirs,
        } => {
            let parent = match (dirs, path.parent()) {
                (Dirs::Create, Some(parent)) => std::fs::create_dir_all(parent),
                (Dirs::Create, None) | (Dirs::Existing, _) => Ok(()),
            };
            let result = parent.and_then(|()| File::create(&path)).and_then(|file| {
                let mut writer = BufWriter::new(file);
                let bytes = match &data {
                    Data::Text(text) => {
                        for chunk in text.chunks() {
                            writer.write_all(chunk.as_bytes())?;
                        }
                        text.len_bytes()
                    }
                    Data::Bytes(bytes) => {
                        writer.write_all(bytes)?;
                        bytes.len()
                    }
                };
                writer.flush()?;
                Ok(Written {
                    bytes,
                    mtime: modified(&path)?,
                })
            });
            JobResult::Written {
                path,
                result: match result {
                    Ok(written) => Ok((Wrote::File(saving), written)),
                    Err(error) => Err((saving.writable(), error.into())),
                },
            }
        }
        Job::Export { path, bytes } => JobResult::Exported {
            result: (std::fs::write(&path, &bytes).map(|()| bytes.len()))
                .map_err(ExportFailed::Write),
            path,
        },
        Job::ExportNotes { note, section } => JobResult::NotesExported {
            result: crate::literature::write(&note, &section),
            note,
        },
        Job::Find { file, texts, query } => {
            let pattern = RegexBuilder::new(&helix_core::regex::escape(&query))
                .case_insensitive(true)
                .build()
                .expect("an escaped query is a valid pattern");
            let mut hits = Vec::new();
            for part in (0..texts.parts()).map(Part) {
                let Some(text) = texts.part(part) else {
                    continue;
                };
                hits.extend(
                    (pattern.find_iter(text.text()))
                        .filter_map(|found| TextSpan::within(part, text.chars_in(found.range()))),
                );
            }
            JobResult::Found { file, query, hits }
        }
        Job::Annotate {
            library,
            file,
            document,
            change,
        } => JobResult::Annotated {
            result: library.write(document, &change),
            file,
            document,
            change,
        },
        Job::SearchAnnotations {
            library,
            query,
            typed,
        } => JobResult::AnnotationsFound {
            typed,
            result: library.search(&query),
        },
        Job::KeepPlace {
            library,
            document,
            at,
        } => JobResult::PlaceKept(library.keep_place(document, at)),
        Job::WritePdf(PdfWrite {
            path,
            file,
            revision,
            on_disk,
            ink,
            fonts,
            how,
        }) => {
            let result = (|| {
                let update = match how {
                    PdfWriting::Save => export::markup::save(&on_disk, &ink, &fonts)?,
                    PdfWriting::Flatten => export::markup::flatten(&on_disk, &ink, &fonts)?,
                };
                let bytes = update.onto(&on_disk.bytes);
                std::fs::write(&path, &bytes)?;
                let written = Written {
                    bytes: bytes.len(),
                    mtime: modified(&path)?,
                };
                Ok((Arc::new(Document::open(bytes.into())?), written))
            })();
            JobResult::Written {
                path,
                result: match result {
                    Ok((on_disk, written)) => Ok((
                        Wrote::Pdf {
                            file,
                            revision,
                            how,
                            on_disk,
                        },
                        written,
                    )),
                    Err(error) => Err((Writable::Pdf(file), WriteError::Pdf(error))),
                },
            }
        }
        Job::Rewritten {
            library,
            document,
            written,
            markup,
        } => JobResult::Rewritten(library.rewritten(document, &written, markup)),
        Job::MarkedUp { library, root } => JobResult::MarkedUp(library.marked_up().map(|paths| {
            (paths.iter())
                .map(|path| library.path_of(path))
                .filter(|path| path.starts_with(&root))
                .collect()
        })),
        Job::PdfText(claim) => JobResult::PdfText {
            page: claim.page,
            result: claim.read().map(|_| ()),
        },
        Job::ExportDrawing {
            export,
            fonts,
            path,
        } => JobResult::Exported {
            result: (::export::render(&export, &fonts).map_err(ExportFailed::Render)).and_then(
                |bytes| {
                    (std::fs::write(&path, &bytes).map(|()| bytes.len()))
                        .map_err(ExportFailed::Write)
                },
            ),
            path,
        },
        Job::Index { root } => JobResult::Indexed(files::walk(&root, &Folder::Root, None)),
        Job::ListDir { root, dir } => {
            let result = tree::list(&root, &dir);
            JobResult::Listed { dir, result }
        }
        Job::Rescan { root, paths } => JobResult::Rescanned(files::rescan(&root, &paths)),
        Job::GitStatus { root } => JobResult::Git(git::status(&root)),
        Job::Reload {
            file,
            path,
            when,
            policy,
        } => {
            let read = match file {
                Reload::Text(buffer) => Reloaded::Text(
                    buffer,
                    read_again(
                        &path,
                        when,
                        |path: &Path| std::fs::read(path),
                        |bytes| (String::from_utf8(bytes).map(Rope::from)).map_err(|_| NotUtf8),
                    ),
                ),
                Reload::Paged(id, fonts) => Reloaded::Paged(
                    id,
                    read_again(
                        &path,
                        when,
                        |path: &Path| std::fs::read(path),
                        |bytes| ink::format::read_paged(&bytes, &fonts),
                    ),
                ),
                Reload::Board(id, fonts) => Reloaded::Board(
                    id,
                    read_again(
                        &path,
                        when,
                        |path: &Path| std::fs::read(path),
                        |bytes| ink::format::read_board(&bytes, &fonts),
                    ),
                ),
                Reload::Pdf(id, library, fonts) => Reloaded::Pdf(
                    id,
                    read_again(
                        &path,
                        when,
                        |path: &Path| std::fs::read(path),
                        |bytes| read_pdf(&path, bytes, &library, &fonts),
                    ),
                ),
                Reload::Image(id, encoding) => Reloaded::Image(
                    id,
                    read_again(
                        &path,
                        when,
                        |path: &Path| std::fs::read(path),
                        |bytes| viewer::probe(&bytes, encoding),
                    ),
                ),
                Reload::Book(id, library) => Reloaded::Book(
                    id,
                    read_again(
                        &path,
                        when,
                        |path: &Path| std::fs::File::open(path),
                        |file| book::read(&path, file, &library),
                    ),
                ),
                Reload::JsonCanvas(id, root) => Reloaded::JsonCanvas(
                    id,
                    read_again(
                        &path,
                        when,
                        |path: &Path| std::fs::read_to_string(path),
                        |text| json_canvas::parse(&text, &root, path.parent().unwrap_or(&root)),
                    ),
                ),
            };
            JobResult::Reloaded { read, policy }
        }
        Job::Fs { root, op } => {
            let result = match &op {
                FsOp::Create {
                    path,
                    kind: EntryKind::File,
                } => {
                    let path = path.to_path(&root);
                    path.parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|()| File::create_new(&path).map(|_| ()))
                }
                FsOp::Create {
                    path,
                    kind: EntryKind::Dir,
                } => std::fs::create_dir_all(path.to_path(&root)),
                FsOp::Rename { from, to } => {
                    let (from, to) = (from.to_path(&root), to.to_path(&root));
                    match to.try_exists() {
                        Ok(true) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
                        Ok(false) => to
                            .parent()
                            .map_or(Ok(()), std::fs::create_dir_all)
                            .and_then(|()| std::fs::rename(&from, &to)),
                        Err(error) => Err(error),
                    }
                }
                FsOp::Copy { from, to } => {
                    let to = to.to_path(&root);
                    File::create_new(&to)
                        .and_then(|mut file| io::copy(&mut File::open(from)?, &mut file))
                        .map(|_| ())
                }
                FsOp::Write { path, bytes } => File::create_new(path.to_path(&root))
                    .and_then(|mut file| io::Write::write_all(&mut file, bytes)),
                FsOp::Remove {
                    path,
                    kind: EntryKind::File,
                } => std::fs::remove_file(path.to_path(&root)),
                FsOp::Remove {
                    path,
                    kind: EntryKind::Dir,
                } => std::fs::remove_dir_all(path.to_path(&root)),
            };
            JobResult::Fs { op, result }
        }
        Job::Grep {
            root,
            files,
            regex,
            generation,
            current,
        } => {
            let (hits, search) = picker::grep(&root, &files, &regex, generation, &current);
            JobResult::Grepped {
                generation,
                hits,
                search,
            }
        }
        Job::Preview {
            root,
            path,
            languages,
        } => {
            let full = path.to_path(&root);
            let bytes = std::fs::metadata(&full).and_then(|meta| {
                match meta.len() > picker::MAX_PREVIEW_BYTES {
                    true => Ok(None),
                    false => std::fs::read(&full).map(Some),
                }
            });
            // Binary files are detected as ripgrep does, by a NUL near the start.
            let preview = match bytes {
                Err(error) => Preview::Failed(error),
                Ok(None) => Preview::TooLarge,
                Ok(Some(bytes)) => match bytes[..bytes.len().min(8192)].contains(&0) {
                    true => Preview::Binary,
                    false => match String::from_utf8(bytes) {
                        Ok(text) => {
                            Preview::Text(TextDoc::new(Rope::from(text), &full, &languages))
                        }
                        Err(_) => Preview::Binary,
                    },
                },
            };
            JobResult::Previewed { path, preview }
        }
        Job::Embed {
            path,
            encoding,
            into,
        } => JobResult::Embedded {
            read: embed::read(&path, encoding),
            path,
            into,
        },
        Job::JsonCanvasFiles { file, wanted } => JobResult::JsonCanvasFiles {
            file,
            files: (wanted.into_iter())
                .map(|(node, path)| (node, json_canvas::embedded(&path)))
                .collect(),
        },
        Job::Probe(image) => JobResult::Probed {
            result: match &image.place {
                ImagePlace::File(path) => viewer::read(path, image.encoding),
                ImagePlace::Zipped { archive, name } => (|| {
                    let modified = std::fs::metadata(archive)?.modified()?;
                    let opened = reader::zip::Archive::open(File::open(archive)?)?;
                    viewer::probe_zipped(&opened, name, image.encoding, modified)
                })(),
            },
            image,
        },
        Job::TexSources { root, files } => JobResult::TexSources(
            (files.iter())
                .filter_map(|file| {
                    let path = file.to_path(&root);
                    match std::fs::metadata(&path).map(|meta| meta.len()) {
                        Ok(size) if size <= TEX_SOURCE_LIMIT => {}
                        Ok(_) | Err(_) => return None,
                    }
                    let text = std::fs::read_to_string(&path).ok()?;
                    Some((path, model::latex::sources::scan(&text)))
                })
                .collect(),
        ),
        Job::Links { root, paths, stamp } => JobResult::Linked {
            stamp,
            reads: backlinks::read(&root, paths),
        },
        Job::DiffBase {
            buffer,
            git_dir,
            path,
            known,
        } => JobResult::Bases {
            buffer,
            result: git::read_bases(&git_dir, &path, known),
            path,
        },
        Job::Diff {
            buffer,
            stamp,
            head,
            index,
            text,
            mut lines,
        } => {
            let outcome = lines.compute(stamp, &head, &index, text);
            JobResult::Diffed {
                buffer,
                stamp,
                lines,
                outcome,
            }
        }
        Job::GitIndex { git_dir, op } => JobResult::GitIndexed {
            result: git::change_index(&git_dir, &op),
            op,
        },
        Job::Parse {
            buffer,
            version,
            text,
            language,
            languages,
        } => JobResult::Parsed {
            buffer,
            version,
            result: tracing::info_span!("syntax parse")
                .in_scope(|| Syntax::new(text.slice(..), language, &languages)),
        },
        Job::ParseHead {
            buffer,
            oid,
            text,
            path,
            languages,
        } => JobResult::HeadParsed {
            buffer,
            oid,
            doc: TextDoc::new(text, &path, &languages),
        },
    }
}

pub fn complete(state: &mut State, result: JobResult, out: &mut Vec<Effect>) {
    let kind = match &result {
        JobResult::Opened { .. } => "opened",
        JobResult::Written { .. } => "written",
        JobResult::Exported { .. } => "exported",
        JobResult::PdfText { .. } => "pdf text",
        JobResult::Found { .. } => "found",
        JobResult::NotesExported { .. } => "notes exported",
        JobResult::Annotated { .. } => "annotated",
        JobResult::AnnotationsFound { .. } => "annotations found",
        JobResult::PlaceKept(_) => "place kept",
        JobResult::Rewritten(_) => "rewritten",
        JobResult::MarkedUp(_) => "marked up",
        JobResult::Typeset(_) => "typeset",
        JobResult::Latex(_) => "latex",
        JobResult::Indexed(_) => "indexed",
        JobResult::Listed { .. } => "listed",
        JobResult::Rescanned(_) => "rescanned",
        JobResult::Git(_) => "git",
        JobResult::Reloaded { .. } => "reloaded",
        JobResult::Fs { .. } => "fs",
        JobResult::Grepped { .. } => "grepped",
        JobResult::Embedded { .. } => "embedded",
        JobResult::Probed { .. } => "probed",
        JobResult::JsonCanvasFiles { .. } => "canvas files",
        JobResult::Previewed { .. } => "previewed",
        JobResult::Linked { .. } => "linked",
        JobResult::TexSources(_) => "tex sources",
        JobResult::Bases { .. } => "bases",
        JobResult::Diffed { .. } => "diffed",
        JobResult::GitIndexed { .. } => "git indexed",
        JobResult::Parsed { .. } => "parsed",
        JobResult::HeadParsed { .. } => "head parsed",
    };
    let _span = tracing::info_span!("complete", kind).entered();
    match result {
        JobResult::Opened { read, result } => apply::opened(state, read, result, out),
        JobResult::Written { path, result } => apply::written(state, path, result, out),
        JobResult::Exported { path, result } => crate::export::exported(state, path, result),
        JobResult::Found { file, query, hits } => crate::reading::found(state, file, query, hits),
        JobResult::NotesExported { note, result } => {
            crate::literature::exported(state, note, result)
        }
        JobResult::Annotated {
            file,
            document,
            change,
            result,
        } => crate::reading::annotated(state, file, document, change, result),
        JobResult::Rewritten(Ok(())) => {}
        JobResult::MarkedUp(Ok(paths)) => crate::drawing::markup::marked_up(state, paths),
        JobResult::Rewritten(Err(error)) | JobResult::MarkedUp(Err(error)) => {
            state.notice = Some(Notice::LibraryFailed {
                reason: error.to_string(),
            })
        }
        JobResult::PlaceKept(Ok(())) => {}
        JobResult::PlaceKept(Err(error)) => {
            state.notice = Some(Notice::LibraryFailed {
                reason: error.to_string(),
            })
        }
        JobResult::AnnotationsFound { typed, result } => {
            picker::annotations_found(state, typed, result)
        }
        JobResult::PdfText { page, result } => match result {
            Ok(()) => {}
            Err(error) => {
                state.notice = Some(model::notice::Notice::PageTextFailed {
                    page: page + 1,
                    reason: error.to_string(),
                })
            }
        },
        JobResult::Typeset(done) => typst::finish(state, done, out),
        JobResult::Latex(done) => crate::render::latex::finish(state, done),
        JobResult::Indexed(walked) => files::indexed(state, walked, out),
        JobResult::Listed { dir, result } => tree::listed(state, dir, result, out),
        JobResult::Rescanned(rescan) => files::rescanned(state, rescan, out),
        JobResult::Git(result) => crate::git_refreshed(state, result, out),
        JobResult::Reloaded { read, policy } => apply::reloaded(state, read, policy),
        JobResult::Fs { op, result } => tree::fs_done(state, op, result, out),
        JobResult::Grepped {
            generation,
            hits,
            search,
        } => picker::grepped(state, generation, hits, search, out),
        JobResult::Embedded { path, into, read } => embed::embedded(state, path, into, read),
        JobResult::Probed { image, result } => figures::probed(&mut state.figures, image, result),
        JobResult::JsonCanvasFiles { file, files } => json_canvas::embeds_read(state, file, files),
        JobResult::Previewed { path, preview } => picker::previewed(state, path, preview),
        JobResult::Linked { stamp, reads } => backlinks::linked(state, stamp, reads, out),
        JobResult::TexSources(files) => crate::render::latex::scanned(state, files),
        JobResult::Bases {
            buffer,
            path,
            result,
        } => track::bases_read(state, buffer, path, result, out),
        JobResult::Diffed {
            buffer,
            stamp,
            lines,
            outcome,
        } => track::diffed(state, buffer, stamp, lines, outcome),
        JobResult::GitIndexed { op, result } => stage::indexed(state, op, result, out),
        JobResult::Parsed {
            buffer,
            version,
            result,
        } => highlight::parsed(state, buffer, version, result),
        JobResult::HeadParsed { buffer, oid, doc } => {
            crate::git::diffview::head_parsed(state, buffer, oid, doc)
        }
    }
}

/// Reads `path` into a document; a missing file opens empty, to be created on write.
pub fn read_file(
    path: &Path,
    root: &Path,
    languages: &Loader,
    fonts: &Fonts,
    library: &Library,
) -> OpenRead {
    let _span = tracing::info_span!("read", ?path).entered();
    match FileKind::of(path) {
        FileKind::Text(kind) => read_text(path, kind, languages),
        FileKind::Paged => read_drawing(
            path,
            |bytes| ink::format::read_paged(bytes, fonts),
            || Paged::new(PageSize::A4, crate::drawing::PAPER),
            |drawing, disk| OpenRead::Paged { drawing, disk },
        ),
        FileKind::Board => read_drawing(
            path,
            |bytes| ink::format::read_board(bytes, fonts),
            || Board::new(crate::drawing::PAPER),
            |drawing, disk| OpenRead::Board { drawing, disk },
        ),
        FileKind::Pdf => match (std::fs::read(path), modified(path)) {
            (Ok(bytes), Ok(mtime)) => match read_pdf(path, bytes, library, fonts) {
                Ok(read) => OpenRead::Pdf {
                    read,
                    disk: Disk::Synced { mtime },
                },
                Err(error) => OpenRead::Unreadable(error),
            },
            (Err(error), _) if error.kind() == io::ErrorKind::IsADirectory => OpenRead::NotAFile,
            (Err(error), _) | (Ok(_), Err(error)) => OpenRead::Failed(error),
        },
        FileKind::Book => match (std::fs::File::open(path), modified(path)) {
            (Ok(file), Ok(mtime)) => match book::read(path, file, library) {
                Ok(read) => OpenRead::Book {
                    read,
                    disk: Disk::Synced { mtime },
                },
                Err(error) => OpenRead::Unreadable(error.into()),
            },
            (Err(error), _) if error.kind() == io::ErrorKind::IsADirectory => OpenRead::NotAFile,
            (Err(error), _) | (Ok(_), Err(error)) => OpenRead::Failed(error),
        },
        FileKind::JsonCanvas => match (std::fs::read_to_string(path), modified(path)) {
            (Ok(text), Ok(mtime)) => {
                match json_canvas::parse(&text, root, path.parent().unwrap_or(root)) {
                    Ok(read) => OpenRead::JsonCanvas {
                        read,
                        disk: Disk::Synced { mtime },
                    },
                    Err(error) => OpenRead::Unreadable(error.into()),
                }
            }
            (Err(error), _) if error.kind() == io::ErrorKind::IsADirectory => OpenRead::NotAFile,
            (Err(error), _) | (Ok(_), Err(error)) => OpenRead::Failed(error),
        },
        FileKind::Image(encoding) => match viewer::read(path, encoding) {
            Ok(Probed { size, modified }) => OpenRead::Image {
                encoding,
                stack: Stack::one(size),
                modified,
            },
            Err(ProbeError::Read(error)) => OpenRead::Failed(error),
            Err(error) => OpenRead::Unreadable(error.into()),
        },
    }
}

fn read_pdf(
    path: &Path,
    bytes: Vec<u8>,
    library: &Library,
    fonts: &Fonts,
) -> Result<PdfRead, Unreadable> {
    let document = Arc::new(Document::open(bytes.into())?);
    let drawn = match export::markup::unmarked(&document)? {
        Some(update) => Arc::new(Document::open(update.onto(&document.bytes).into())?),
        None => document.clone(),
    };
    let ink = match document.blob() {
        Some(blob) => ink::format::read_markup(&blob, drawn.clone(), fonts)?,
        None => Paged::over_pdf(drawn.clone()),
    };
    let hash = FastHash::of(&document.bytes);
    let (notes, said) =
        crate::reading::notes(library, path, hash, document.bytes.len() as u64, &document);
    Ok(PdfRead {
        on_disk: document,
        drawn,
        ink,
        notes,
        said,
    })
}

fn read_drawing<D>(
    path: &Path,
    read: impl FnOnce(&[u8]) -> Result<D, FormatError>,
    blank: impl FnOnce() -> D,
    open: impl FnOnce(D, Disk) -> OpenRead,
) -> OpenRead {
    match (std::fs::read(path), modified(path)) {
        (Ok(bytes), Ok(mtime)) => match read(&bytes) {
            Ok(drawing) => open(drawing, Disk::Synced { mtime }),
            Err(error) => OpenRead::Unreadable(error.into()),
        },
        (Ok(_), Err(error)) => OpenRead::Failed(error),
        (Err(error), _) if error.kind() == io::ErrorKind::NotFound => open(blank(), Disk::New),
        (Err(error), _) if error.kind() == io::ErrorKind::IsADirectory => OpenRead::NotAFile,
        (Err(error), _) => OpenRead::Failed(error),
    }
}

fn read_text(path: &Path, kind: TextKind, languages: &Loader) -> OpenRead {
    match std::fs::read(path) {
        Ok(bytes) => match (String::from_utf8(bytes), modified(path)) {
            (Ok(text), Ok(mtime)) => OpenRead::Text {
                kind,
                doc: TextDoc::unparsed(Rope::from(text), path, languages),
                disk: Disk::Synced { mtime },
            },
            (Err(_), _) => OpenRead::NotUtf8,
            (Ok(_), Err(error)) => OpenRead::Failed(error),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => OpenRead::Text {
            kind,
            doc: TextDoc::unparsed(Rope::new(), path, languages),
            disk: Disk::New,
        },
        Err(error) if error.kind() == io::ErrorKind::IsADirectory => OpenRead::NotAFile,
        Err(error) => OpenRead::Failed(error),
    }
}
