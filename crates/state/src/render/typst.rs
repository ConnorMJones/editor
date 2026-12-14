//! The state decides what to typeset and keeps the results; the host owns the typesetter.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use helix_core::Rope;
use model::notice::Notice;
use model::sheet::{Spot, Stack};
use model::typeset::{Compilation, DocumentError, Jump, PageHash, Svg, Warning};
use slotmap::SlotMap;

use crate::file::DiskFile;
use crate::job::Job;
use crate::project::path::TextKind;
use crate::render::figures::{self, Look};
use crate::render::markdown::Figure;
#[cfg(feature = "typeset")]
use crate::render::markdown::FigureKind;
use crate::render::pages::{self, Compiles, Errors, Locating, Outcome};
use crate::text::buffer::{Buffer, BufferId};
use crate::view::layout::PaneId;
use crate::view::layout::TabPane;
use crate::view::tab::{BesideMut, PagesOf, ShowingMut, TextTabs};
use crate::{Effect, State};
use model::job::Busy;

pub enum Request {
    Figure {
        figure: Figure,
        look: Look,
        source: Arc<str>,
    },
    Pages {
        buffer: BufferId,
        version: u64,
        root: PathBuf,
        main: PathBuf,
        text: Rope,
        drawn: Range<usize>,
    },
    Page {
        buffer: BufferId,
        main: PathBuf,
        page: usize,
        hash: PageHash,
    },
    /// Where byte `cursor` of `main` landed on its pages.
    Locate {
        buffer: BufferId,
        main: PathBuf,
        cursor: usize,
    },
    /// What a click at `at` on a page of `main` leads to, for the preview in `pane`.
    Click {
        pane: PaneId,
        main: PathBuf,
        at: Spot,
    },
    Pdf {
        root: PathBuf,
        main: PathBuf,
        text: Rope,
        out: PathBuf,
    },
}

/// typst named a place that could not be resolved; the typesetter logged why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClickFailed;

pub enum Done {
    Figure {
        figure: Figure,
        look: Look,
        result: Result<Svg, String>,
    },
    Pages {
        buffer: BufferId,
        version: u64,
        compiled: Compilation,
    },
    Page {
        buffer: BufferId,
        page: usize,
        hash: PageHash,
        svg: Option<Svg>,
    },
    Pdf {
        out: PathBuf,
        result: Result<Vec<u8>, DocumentError>,
    },
    Located {
        buffer: BufferId,
        at: Option<Spot>,
    },
    Clicked {
        pane: PaneId,
        jump: Result<Option<Jump>, ClickFailed>,
    },
}

/// A `.typ` buffer's preview: the pages of its last good compile and how the latest went.
pub struct Typst {
    pub compile: Busy,
    /// `TextDoc::version` of the compile in flight or last sent.
    pub requested: Option<u64>,
    pub pages: Option<Compiled>,
    pub outcome: Outcome,
    /// Project files other than the main one the last compile read; saving one recompiles.
    pub deps: Vec<PathBuf>,
    pub locate: Busy,
}

pub struct Compiled {
    pub version: u64,
    pub pages: Vec<TypstPage>,
    /// The pages' sizes stacked, in step with `pages`.
    pub stack: Stack,
    pub warnings: Vec<Warning>,
}

pub struct TypstPage {
    pub hash: PageHash,
    pub svg: PageSvg,
    pub before: Option<Svg>,
}

pub enum PageSvg {
    Absent,
    Pending,
    Ready(Svg),
}

impl Typst {
    pub fn new() -> Typst {
        Typst {
            compile: Busy::Idle,
            requested: None,
            pages: None,
            outcome: Outcome::Pending,
            deps: Vec::new(),
            locate: Busy::Idle,
        }
    }
}

/// The directory a typst file compiles under: the project root, or the file's folder outside it.
pub fn root_of<'a>(root: &'a Path, main: &'a Path) -> &'a Path {
    match main.starts_with(root) {
        true => root,
        false => main.parent().unwrap_or(root),
    }
}

/// Starts a compile of each shown typst document whose version has none yet, unless one runs.
pub fn request_pages(
    compiles: &mut Compiles,
    buffers: &SlotMap<BufferId, Buffer>,
    root: &Path,
    shown: &[(BufferId, Range<usize>)],
    out: &mut Vec<Effect>,
) {
    for (id, drawn) in shown.iter().cloned() {
        let (
            Some(Buffer {
                file: DiskFile { path, .. },
                doc,
                ..
            }),
            Some(typst),
        ) = (buffers.get(id), compiles.get_mut(id))
        else {
            continue;
        };
        let version = doc.version;
        match (typst.compile, typst.requested == Some(version)) {
            (Busy::Running, _) | (Busy::Idle, true) => {}
            (Busy::Idle, false) => {
                typst.compile = Busy::Running;
                typst.requested = Some(version);
                out.push(Effect::Typeset(Request::Pages {
                    buffer: id,
                    version,
                    root: root_of(root, path).to_owned(),
                    main: path.to_path_buf(),
                    text: doc.text.clone(),
                    drawn,
                }));
            }
        }
    }
}

/// `:export-pdf`: compiles the focused typst buffer to `<file>.pdf` beside it.
pub fn export_pdf(state: &mut State, out: &mut Vec<Effect>) {
    let focus = state.layout.focus();
    let Some(view) = state
        .layout
        .panes()
        .get(focus)
        .and_then(|pane| pane.active_text())
    else {
        state.notice = Some(Notice::NoBuffer);
        return;
    };
    let Buffer {
        file: DiskFile { path, .. },
        kind,
        doc,
        ..
    } = &state.buffers[view.buffer()];
    let notice = match kind {
        TextKind::Typst => {
            out.push(Effect::Typeset(Request::Pdf {
                root: root_of(state.project.root.path(), path).to_owned(),
                main: path.to_path_buf(),
                text: doc.text.clone(),
                out: path.with_extension("pdf"),
            }));
            return;
        }
        TextKind::Markdown => Notice::MarkdownExport,
        TextKind::Code | TextKind::Latex => Notice::NotTypst {
            path: path.to_path_buf(),
        },
    };
    state.notice = Some(notice);
}

/// Takes a finished typeset; results for another look, version or a closed view are dropped.
pub fn finish(state: &mut State, done: Done, out: &mut Vec<Effect>) {
    match done {
        Done::Figure {
            figure,
            look,
            result,
        } => figures::filled(&mut state.figures, figure, look, result),
        Done::Pages {
            buffer,
            version,
            compiled: Compilation { result, deps },
        } => {
            let State {
                buffers,
                compiles,
                notice,
                ..
            } = state;
            let (
                Some(Buffer {
                    file: DiskFile { path, .. },
                    doc,
                    ..
                }),
                Some(typst),
            ) = (buffers.get(buffer), compiles.get_mut(buffer))
            else {
                return;
            };
            let current = doc.version;
            typst.compile = Busy::Idle;
            typst.deps = deps.into_iter().filter(|dep| **dep != **path).collect();
            match (version == current, result) {
                (false, _) => {}
                (true, Ok(pages)) => {
                    let previous: Vec<Option<Svg>> = (typst.pages.iter())
                        .flat_map(|compiled| &compiled.pages)
                        .map(|page| match &page.svg {
                            PageSvg::Ready(svg) => Some(svg.clone()),
                            PageSvg::Absent | PageSvg::Pending => page.before.clone(),
                        })
                        .collect();
                    let mut kept: HashMap<PageHash, Svg> = (typst.pages.take())
                        .into_iter()
                        .flat_map(|compiled| compiled.pages)
                        .filter_map(|page| match page.svg {
                            PageSvg::Ready(svg) => Some((page.hash, svg)),
                            PageSvg::Absent | PageSvg::Pending => None,
                        })
                        .collect();
                    let mut drawn: HashMap<usize, Svg> = pages.drawn.into_iter().collect();
                    let pages_now = (pages.hashes.iter().enumerate())
                        .map(|(index, &hash)| TypstPage {
                            hash,
                            svg: match (drawn.remove(&index), kept.remove(&hash)) {
                                (Some(svg), _) | (None, Some(svg)) => PageSvg::Ready(svg),
                                (None, None) => PageSvg::Absent,
                            },
                            before: previous.get(index).cloned().flatten(),
                        })
                        .collect();
                    typst.pages = Some(Compiled {
                        version,
                        stack: pages.stack,
                        pages: pages_now,
                        warnings: pages.warnings,
                    });
                    typst.outcome = Outcome::Done;
                }
                (true, Err(error)) => {
                    let errors = errors_of(error);
                    match &typst.outcome {
                        Outcome::Failed(_) => {}
                        Outcome::Pending | Outcome::Done => {
                            *notice = Some(Notice::TypstErrors {
                                first: errors.first().clone(),
                                count: errors.all().len(),
                            })
                        }
                    }
                    typst.outcome = Outcome::Failed(errors);
                }
            }
        }
        Done::Page {
            buffer,
            page,
            hash,
            svg,
        } => {
            let slot = (state.compiles.get_mut(buffer))
                .and_then(|typst| typst.pages.as_mut())
                .and_then(|compiled| compiled.pages.get_mut(page))
                .filter(|slot| slot.hash == hash);
            match (slot, svg) {
                (Some(slot), Some(svg)) => slot.svg = PageSvg::Ready(svg),
                (Some(slot), None) => slot.svg = PageSvg::Absent,
                (None, _) => {}
            }
        }
        Done::Located { buffer, at } => {
            let State {
                layout, compiles, ..
            } = state;
            let Some(typst) = compiles.get_mut(buffer) else {
                return;
            };
            // The next sync asks again for a cursor that moved meanwhile.
            typst.locate = Busy::Idle;
            // Pages waiting on a source line, or beside the source, go to where it landed.
            for pane in layout.panes_mut().map(|(_, pane)| pane) {
                let Some(ShowingMut::Pages(text, view, beside, PagesOf::Typst)) =
                    pane.active_text_mut().map(TextTabs::showing_mut)
                else {
                    continue;
                };
                match (text.buffer() == buffer, view.locating, beside, at) {
                    (true, Locating::Line(_), _, None) => view.locating = Locating::Settled,
                    (true, Locating::Line(_), _, Some(at))
                    | (true, _, BesideMut::Source(..), Some(at)) => view.show(at),
                    (true, _, _, _) | (false, _, _, _) => {}
                }
            }
        }
        Done::Clicked { pane, jump } => match jump {
            Ok(Some(to)) => pages::jump(state, pane, to, out),
            Ok(None) => {}
            Err(ClickFailed) => state.notice = Some(Notice::JumpFailed),
        },
        Done::Pdf { out: path, result } => match result {
            Ok(bytes) => out.push(Effect::Job(Job::Export { path, bytes })),
            Err(error) => {
                let errors = errors_of(error);
                state.notice = Some(Notice::TypstErrors {
                    first: errors.first().clone(),
                    count: errors.all().len(),
                });
            }
        },
    }
}

/// The errors of a failed compile, never empty.
fn errors_of(error: DocumentError) -> Errors {
    let message = error.to_string();
    match error {
        DocumentError::Compile(diagnostics) => Errors::of(diagnostics.errors, &message),
        DocumentError::OutsideRoot { .. } | DocumentError::NoPages => {
            Errors::of(Vec::new(), &message)
        }
    }
}

/// Answers `request` on the host's typesetter; `text` is a reused buffer for document sources.
#[cfg(feature = "typeset")]
pub fn run(typesetter: &mut ::typeset::Typesetter, request: Request, text: &mut String) -> Done {
    let mut source = |rope: &Rope| {
        text.clear();
        for chunk in rope.chunks() {
            text.push_str(chunk);
        }
    };
    match request {
        Request::Figure {
            figure,
            look,
            source,
        } => {
            let result = match figure.kind {
                FigureKind::Math(display) => {
                    typesetter.math(&source, display, look.text, look.prose_size)
                }
                FigureKind::Mermaid => typesetter.mermaid(&source, &look.palette),
            };
            Done::Figure {
                figure,
                look,
                result: result.map_err(|error| error.to_string()),
            }
        }
        Request::Pages {
            buffer,
            version,
            root,
            main,
            text: rope,
            drawn,
        } => {
            source(&rope);
            Done::Pages {
                buffer,
                version,
                compiled: typesetter.typst_pages(&root, &main, text, drawn),
            }
        }
        Request::Page {
            buffer,
            main,
            page,
            hash,
        } => Done::Page {
            buffer,
            page,
            hash,
            svg: typesetter.page(&main, page, hash),
        },
        Request::Locate {
            buffer,
            main,
            cursor,
        } => Done::Located {
            buffer,
            at: typesetter.locate(&main, cursor),
        },
        Request::Click { pane, main, at } => Done::Clicked {
            pane,
            jump: typesetter.click(&main, at).map_err(|error| {
                tracing::warn!(%error, "typst click");
                ClickFailed
            }),
        },
        Request::Pdf {
            root,
            main,
            text: rope,
            out,
        } => {
            source(&rope);
            Done::Pdf {
                out,
                result: typesetter.typst_pdf(&root, &main, text),
            }
        }
    }
}

/// Compiles that read one of `paths` run again.
pub fn invalidate(compiles: &mut Compiles, paths: &[PathBuf]) {
    let read = |typst: &&mut Typst| typst.deps.iter().any(|dep| paths.contains(dep));
    for typst in compiles.values_mut().filter(read) {
        typst.requested = None;
    }
}
