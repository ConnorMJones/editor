use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const SOCKET_ENV: &str = "EDT_FORK_SOCKET";
pub const ROOTS_ENV: &str = "EDT_FORK_ROOTS";
pub const EVERY_ENV: &str = "EDT_FORK_EVERY_MS";
pub const OFF_ENV: &str = "EDT_FORK_OFF";
pub const START_ENV: &str = "EDT_FORK_START";
pub const TERMINAL_ENV: &str = "EDT_FORK_TERMINAL";
pub const MARKS: [(&str, Marked); 3] = [
    ("edt-checkpoint-preamble.tex", Marked::Preamble),
    ("edt-checkpoint-document.tex", Marked::BeginDocument),
    ("edt-checkpoint-page.tex", Marked::Page),
];
pub const HOOKS: &str = "edt-fork.tex";
pub const STOP: &str = "edt-stop.tex";
pub const STOP_TEXT: &str = "\\edt@stop\n";
pub const PAGES_SO_FAR: &str = "edt-pages-so-far";
pub const DEFAULT_EVERY_MS: u64 = 20;
pub const FIRST_RUN: RunId = RunId(0);

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CheckpointId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Digest(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Report {
    Hello {
        pid: i32,
        run: RunId,
        process: Process,
    },
    Checkpoint(Checkpoint),
    Failed(Failure),
    PagesSoFar {
        pages: PageCount,
    },
    Exiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Process {
    Running,
    EndingEarly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Failure {
    #[error("a frozen checkpoint could not fork")]
    Fork,
    #[error("{} could not be restored to its checkpoint", .file.display())]
    Restore { file: PathBuf },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    Resume { run: RunId, resume: Resume },
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Continue,
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RunId(pub u64);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    pub line: Option<LineMark>,
    pub unsaved: UnsavedFiles,
    pub stop_after: Option<PageCount>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsavedFiles(pub Vec<UnsavedCopy>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsavedCopy {
    pub original: PathBuf,
    pub copy: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PageCount(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: CheckpointId,
    pub at: Mark,
    pub reads: Vec<Read>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marked {
    Preamble,
    BeginDocument,
    Page,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mark {
    Preamble,
    BeginDocument,
    Page(PageCount),
    Line(LineMark),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineMark {
    pub file: PathBuf,
    pub line: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    pub file: PathBuf,
    pub seen: Seen,
}

pub enum Now {
    Absent,
    Present {
        prefixes: Vec<(u64, Digest)>,
        whole: Digest,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Seen {
    Open { offset: u64, digest: Digest },
    Closed { digest: Digest },
    Absent,
}

impl Digest {
    pub const EMPTY: Digest = Digest(FNV_OFFSET);

    pub fn add(self, byte: u8) -> Digest {
        Digest((self.0 ^ u64::from(byte)).wrapping_mul(FNV_PRIME))
    }

    pub fn of(bytes: &[u8]) -> Digest {
        bytes
            .iter()
            .fold(Digest::EMPTY, |digest, byte| digest.add(*byte))
    }
}

impl UnsavedFiles {
    pub fn copy_of(&self, original: &Path) -> Option<&Path> {
        (self.0.iter())
            .find(|unsaved| unsaved.original == original)
            .map(|unsaved| unsaved.copy.as_path())
    }
}

impl Read {
    pub fn still(&self, current: Option<&[u8]>) -> bool {
        let offsets = match self.seen {
            Seen::Open { offset, .. } => vec![offset],
            Seen::Closed { .. } | Seen::Absent => Vec::new(),
        };
        Now::of(current, &offsets).holds(self.seen)
    }
}

impl Now {
    pub fn of(current: Option<&[u8]>, offsets: &[u64]) -> Now {
        match current {
            None => Now::Absent,
            Some(bytes) => {
                let mut digest = Digest::EMPTY;
                let mut at = 0;
                let mut prefixes = Vec::with_capacity(offsets.len());
                for &offset in offsets
                    .iter()
                    .filter(|offset| **offset <= bytes.len() as u64)
                {
                    digest = bytes[at..offset as usize]
                        .iter()
                        .fold(digest, |digest, byte| digest.add(*byte));
                    at = offset as usize;
                    prefixes.push((offset, digest));
                }
                let whole = bytes[at..]
                    .iter()
                    .fold(digest, |digest, byte| digest.add(*byte));
                Now::Present { prefixes, whole }
            }
        }
    }

    pub fn holds(&self, seen: Seen) -> bool {
        match (self, seen) {
            (Now::Present { prefixes, .. }, Seen::Open { offset, digest }) => (prefixes
                .binary_search_by_key(&offset, |(at, _)| *at))
            .is_ok_and(|index| prefixes[index].1 == digest),
            (Now::Present { whole, .. }, Seen::Closed { digest }) => *whole == digest,
            (Now::Absent, Seen::Absent) => true,
            (Now::Present { .. }, Seen::Absent)
            | (Now::Absent, Seen::Open { .. } | Seen::Closed { .. }) => false,
        }
    }
}

pub fn newest_valid<'a>(
    checkpoints: impl IntoIterator<Item = &'a Checkpoint>,
    read: &mut dyn FnMut(&Path) -> Option<Vec<u8>>,
) -> Option<CheckpointId> {
    let checkpoints: Vec<&Checkpoint> = checkpoints.into_iter().collect();
    let mut offsets: HashMap<&Path, Vec<u64>> = HashMap::new();
    for seen in checkpoints.iter().flat_map(|checkpoint| &checkpoint.reads) {
        let wanted = offsets.entry(&seen.file).or_default();
        match seen.seen {
            Seen::Open { offset, .. } => wanted.push(offset),
            Seen::Closed { .. } | Seen::Absent => {}
        }
    }
    let now: HashMap<&Path, Now> = (offsets.into_iter())
        .map(|(file, mut wanted)| {
            wanted.sort_unstable();
            wanted.dedup();
            (file, Now::of(read(file).as_deref(), &wanted))
        })
        .collect();
    (checkpoints.into_iter())
        .filter(|checkpoint| {
            (checkpoint.reads.iter()).all(|seen| {
                now.get(seen.file.as_path())
                    .is_some_and(|now| now.holds(seen.seen))
            })
        })
        .map(|checkpoint| checkpoint.id)
        .max()
}
