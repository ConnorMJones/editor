use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use model::notice::Notice;

use crate::book::BookId;
use crate::drawing::{BoardId, PagedId, PdfId};
use crate::git::navigate::Edge;
use crate::job::{DiskRead, Missed, NotUtf8, OnChange, ReloadPolicy};
use crate::json_canvas::JsonCanvasId;
use crate::text::buffer::{BufferId, Saved};
use crate::view::layout::PaneId;
use crate::view::panes::Arrive;
use crate::viewer::ImageId;
use helix_core::SmallVec;
use model::config::OpenAs;
use model::typeset::LineColumn;
use slotmap::new_key_type;

new_key_type! {
    pub struct ReadId;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disk {
    Synced { mtime: SystemTime },
    New,
    ChangedExternally { mtime: SystemTime },
    Deleted,
}

pub struct DiskFile<R> {
    pub path: Arc<Path>,
    pub disk: Disk,
    saved: R, // private: only a write or a reload moves it. Set anywhere else, a changed file shows as saved.
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    Text(BufferId),
    Paged(PagedId),
    Board(BoardId),
    Pdf(PdfId),
    Image(ImageId),
    Book(BookId),
    JsonCanvas(JsonCanvasId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writable {
    Text(BufferId),
    Paged(PagedId),
    Board(BoardId),
    Pdf(PdfId),
    JsonCanvas(JsonCanvasId),
}

pub struct Read {
    pub path: PathBuf,
    pub waiting: SmallVec<[Waiter; 1]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiter {
    pub pane: PaneId,
    pub arrive: Arrive,
    pub open: OpenAs,
    pub to: Option<Target>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Position(LineColumn),
    Hunk(Edge),
    Heading(String),
    Saved(Saved),
    Reader(crate::reading::Landing),
}

pub trait OpenFile {
    type Revision: Copy + Eq;

    fn file(&self) -> &DiskFile<Self::Revision>;
    fn file_mut(&mut self) -> &mut DiskFile<Self::Revision>;
    fn revision(&self) -> Self::Revision;

    fn is_modified(&self) -> bool {
        !self.file().is_saved(self.revision())
    }

    // The content a read from disk puts in place, once it is neither flagged, unreadable nor missed.
    fn settle<T, E: ReadError>(
        &mut self,
        read: DiskRead<T, E>,
        policy: ReloadPolicy,
        notice: &mut Option<Notice>,
    ) -> Option<(T, SystemTime)> {
        let unsaved = self.is_modified();
        let file = self.file_mut();
        let path = || file.path.to_path_buf();
        match read {
            DiskRead::Changed { content, mtime } => match policy.on_change(unsaved) {
                OnChange::Flag => {
                    *notice = Some(Notice::ChangedOnDisk { path: path() });
                    file.disk = Disk::ChangedExternally { mtime };
                    None
                }
                OnChange::Replace => Some((content, mtime)),
            },
            DiskRead::Unreadable(error) => {
                *notice = Some(error.notice(path()));
                None
            }
            DiskRead::Missed(Missed::Unchanged) => None,
            DiskRead::Missed(Missed::Missing) => {
                *notice = Some(Notice::DeletedOnDisk { path: path() });
                file.disk = Disk::Deleted;
                None
            }
            DiskRead::Missed(Missed::Failed(error)) => {
                tracing::warn!(%error, path = ?file.path, "reload failed");
                *notice = Some(Notice::ReloadFailed {
                    path: path(),
                    error,
                });
                None
            }
        }
    }

    // The contents now match the disk as of `mtime`.
    fn synced(&mut self, mtime: SystemTime) {
        let revision = self.revision();
        self.file_mut().written(revision, mtime);
    }
}

pub trait AnyFile {
    fn path(&self) -> &Path;
    fn disk(&self) -> Disk;
    fn is_modified(&self) -> bool;
    fn moved(&mut self, path: Arc<Path>);
}

pub trait ReadError {
    fn notice(self, path: PathBuf) -> Notice;
}

impl<R: Copy + Eq> DiskFile<R> {
    pub fn new(path: Arc<Path>, disk: Disk, saved: R) -> DiskFile<R> {
        DiskFile { path, disk, saved }
    }

    pub fn is_saved(&self, revision: R) -> bool {
        self.saved == revision
    }

    pub fn written(&mut self, revision: R, mtime: SystemTime) {
        self.saved = revision;
        self.disk = Disk::Synced { mtime };
    }
}

impl<F: OpenFile> AnyFile for F {
    fn path(&self) -> &Path {
        &self.file().path
    }

    fn disk(&self) -> Disk {
        self.file().disk
    }

    fn is_modified(&self) -> bool {
        OpenFile::is_modified(self)
    }

    fn moved(&mut self, path: Arc<Path>) {
        let file = self.file_mut();
        file.path = path;
        file.disk = Disk::New;
    }
}

impl ReadError for NotUtf8 {
    fn notice(self, path: PathBuf) -> Notice {
        Notice::NotUtf8 { path }
    }
}

impl<E: std::fmt::Display> ReadError for E {
    fn notice(self, path: PathBuf) -> Notice {
        Notice::Unreadable {
            path,
            reason: self.to_string(),
        }
    }
}

impl Opened {
    pub fn writable(self) -> Option<Writable> {
        match self {
            Opened::Text(buffer) => Some(Writable::Text(buffer)),
            Opened::Paged(id) => Some(Writable::Paged(id)),
            Opened::Board(id) => Some(Writable::Board(id)),
            Opened::Pdf(id) => Some(Writable::Pdf(id)),
            Opened::JsonCanvas(id) => Some(Writable::JsonCanvas(id)),
            Opened::Image(_) | Opened::Book(_) => None,
        }
    }
}

impl From<Writable> for Opened {
    fn from(file: Writable) -> Opened {
        match file {
            Writable::Text(buffer) => Opened::Text(buffer),
            Writable::Paged(id) => Opened::Paged(id),
            Writable::Board(id) => Opened::Board(id),
            Writable::Pdf(id) => Opened::Pdf(id),
            Writable::JsonCanvas(id) => Opened::JsonCanvas(id),
        }
    }
}
