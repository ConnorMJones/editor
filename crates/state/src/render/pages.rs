//! Typst rendered as fixed pages.

use std::ops::Range;
use std::path::PathBuf;

use helix_core::SmallVec;
use model::command::{ReadMove, Shown};
use model::config::OpenAs;
use model::geom::{self, Point, Vector};
use model::job::Busy;
use model::latex::{BadMain, Progress};
use model::notice::Notice;
use model::sheet::{Measure, PageIndex, SheetView, Spot, Stack, Viewport};
use model::typeset::{Diagnostic, LineColumn, Origin, PagePoint, SourceFile, Warning};
use model::units::Pt;
use slotmap::SecondaryMap;

use crate::project::Project;
use crate::render::latex::{self, MainOf, TreeState};
use crate::render::typeset::{self, Compiled, Outcome, PageSvg, Typst};
use crate::render::{Opening, Rendering, step};
use crate::text::buffer::{BufferId, Position, Target};
use crate::view::layout::{Pane, PaneId};
use crate::view::layout::{TabLayout, TabPane};
use crate::view::panes::{self, Arrive};
use crate::view::tab::{BesideMut, PagesOf, Showing, TextTabs};
use crate::{Effect, State};

const DRAWN_AROUND: usize = 1;
const KEPT_AROUND: usize = 2;

/// The compile state of every buffer a pages view shows.
pub type Compiles = SecondaryMap<BufferId, Typst>;

/// Where a rendered typst tab looks, and how it scales its pages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PagesState {
    pub view: SheetView,
    pub locating: Locating,
    /// The pane as last drawn, for keys that move by its lines or part of it.
    pub last: Option<Measure>,
}

/// Whether the view waits for the typesetter to place a source line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locating {
    Settled,
    Line(usize),
}

/// The source cursor a split's pages last went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PagesSeen {
    pub cursor: usize,
}

pub enum Status<'a> {
    Pages {
        errors: &'a [Diagnostic],
        warnings: &'a [Warning],
        drawn: Drawn,
        look: Look,
    },
    NoMain,
    Finding,
    Ambiguous(&'a [PathBuf]),
    Unusable(&'a BadMain),
    Installing(Progress),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drawn {
    Yes,
    Waiting,
    No,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Current,
    Stale,
}

impl Rendering for PagesState {
    type Seen = PagesSeen;

    fn open(at: Opening) -> PagesState {
        let (page, locating) = match at {
            Opening::Line(line) => (0, Locating::Line(line)),
            Opening::Item(page) => (page, Locating::Settled),
        };
        PagesState {
            view: SheetView::on(PageIndex(page)),
            locating,
            last: None,
        }
    }
}

impl PagesState {
    /// Centres the view on `at`, which settles a wait for a line.
    pub fn show(&mut self, at: PagePoint) {
        self.view.centre = Spot {
            page: PageIndex(at.page),
            at: Point::new(at.x.0, at.y.0),
        };
        self.locating = Locating::Settled;
    }
}

/// Keeps compiles for open pages tabs, compiles the shown ones and locates source lines.
pub fn sync(state: &mut State, out: &mut Vec<Effect>) {
    let State {
        layout,
        buffers,
        project: Project { root, .. },
        compiles,
        ..
    } = state;
    compiles.retain(|buffer, _| {
        (layout.panes().values().flat_map(Pane::items)).any(|item| {
            match item.tab.as_text().map(TextTabs::showing) {
                Some(Showing::Pages(text, _, _, PagesOf::Typst)) => text.buffer() == buffer,
                Some(
                    Showing::Pages(_, _, _, PagesOf::Latex)
                    | Showing::Source(_)
                    | Showing::Diff(..)
                    | Showing::Document(..),
                )
                | None => false,
            }
        })
    });
    let shown: SmallVec<[(PaneId, BufferId); 4]> = (layout.panes().iter())
        .filter_map(
            |(pane, target)| match target.active_text().map(|tab| tab.showing()) {
                Some(Showing::Pages(text, _, _, PagesOf::Typst)) => Some((pane, text.buffer())),
                Some(
                    Showing::Pages(_, _, _, PagesOf::Latex)
                    | Showing::Source(_)
                    | Showing::Diff(..)
                    | Showing::Document(..),
                )
                | None => None,
            },
        )
        .collect();
    let mut seen: SmallVec<[(BufferId, Range<usize>); 4]> = SmallVec::new();
    for &(pane, buffer) in &shown {
        match compiles.get(buffer) {
            Some(_) => {}
            None => {
                compiles.insert(buffer, Typst::new());
            }
        }
        let Some((_, view, _)) = layout.pages_mut(pane) else {
            continue;
        };
        let stack = compiles[buffer]
            .pages
            .as_ref()
            .map(|compiled| &compiled.stack);
        let pages = match (stack, view.last) {
            (Some(stack), Some(Measure { viewport, .. })) => view.view.frame(stack, viewport).pages,
            (Some(_) | None, _) => {
                let centre = view.view.centre.page.0;
                centre..centre + 1
            }
        };
        seen.push((buffer, pages));
    }
    let drawn = |buffer: BufferId| {
        (seen.iter().filter(|(shown, _)| *shown == buffer))
            .map(|(_, pages)| pages.start.saturating_sub(DRAWN_AROUND)..pages.end + DRAWN_AROUND)
            .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
            .unwrap_or(0..0)
    };
    let wanted: SmallVec<[(BufferId, Range<usize>); 4]> = (shown.iter())
        .map(|&(_, buffer)| (buffer, drawn(buffer)))
        .collect();
    typeset::request_pages(compiles, buffers, root.path(), &wanted, out);
    for (buffer, typst) in compiles.iter_mut() {
        let (Busy::Idle, Some(compiled)) = (typst.compile, typst.pages.as_mut()) else {
            continue;
        };
        let away = |index: usize| {
            (seen.iter().filter(|(shown, _)| *shown == buffer))
                .map(|(_, pages)| {
                    (pages.start.saturating_sub(index)).max((index + 1).saturating_sub(pages.end))
                })
                .min()
        };
        for (index, page) in compiled.pages.iter_mut().enumerate() {
            match (away(index), &page.svg) {
                (Some(away), PageSvg::Absent) if away <= DRAWN_AROUND => {
                    page.svg = PageSvg::Pending;
                    out.push(Effect::Typeset(typeset::Request::Page {
                        buffer,
                        main: buffers[buffer].path.clone(),
                        page: index,
                        hash: page.hash,
                    }));
                }
                (None, PageSvg::Ready(_)) => page.svg = PageSvg::Absent,
                (Some(away), PageSvg::Ready(_)) if away > KEPT_AROUND => page.svg = PageSvg::Absent,
                (Some(_) | None, PageSvg::Absent | PageSvg::Pending | PageSvg::Ready(_)) => {}
            }
        }
    }
    for &(pane, buffer) in &shown {
        let doc = &buffers[buffer].doc;
        let (Some((text, view, beside)), Some(typst)) =
            (layout.pages_mut(pane), compiles.get_mut(buffer))
        else {
            continue;
        };
        let rope = doc.text.slice(..);
        let at = text.selection.primary().cursor(rope);
        let cursor = rope.char_to_line(at);
        // Beside the source the pages follow its cursor, seen once its lookup starts.
        let wanted = match (&typst.pages, view.locating, beside) {
            (None, _, _) => None,
            (Some(_), Locating::Line(line), _) => Some((
                doc.text.line_to_byte(line.min(doc.text.len_lines() - 1)),
                None,
            )),
            (Some(_), _, BesideMut::Source(Some(seen), _)) if seen.cursor == cursor => None,
            (Some(_), _, BesideMut::Source(seen, _)) => Some((rope.char_to_byte(at), Some(seen))),
            (Some(_), _, BesideMut::Alone) => None,
        };
        match (wanted, typst.locate) {
            (Some((byte, seen)), Busy::Idle) => {
                typst.locate = Busy::Running;
                match seen {
                    Some(seen) => *seen = Some(PagesSeen { cursor }),
                    None => {}
                }
                out.push(Effect::Typeset(typeset::Request::Locate {
                    buffer,
                    main: buffers[buffer].path.clone(),
                    cursor: byte,
                }));
            }
            (Some(_), Busy::Running) | (None, _) => {}
        }
    }
}

/// Keys move by the host's lines and viewports; before the first draw or compile they wait.
pub fn moved(view: &mut PagesState, stack: Option<&Stack>, motion: ReadMove) {
    let Some(stack) = stack else {
        return;
    };
    match motion {
        ReadMove::Scroll(direction, by) => match view.last {
            Some(Measure { viewport, line }) => {
                let (lines, half_pages) = step(direction, by);
                let down = line.0 * lines as f32 + viewport.height.get() * 0.5 * half_pages as f32;
                view.view.pan(stack, viewport, Vector::new(0.0, down))
            }
            None => {}
        },
        ReadMove::Top => view.view.go_to(stack, PageIndex(0), viewport(view)),
        ReadMove::Bottom => view.view.go_to(stack, stack.last(), viewport(view)),
    }
}

fn viewport(view: &PagesState) -> Option<Viewport> {
    view.last.map(|measure| measure.viewport)
}

/// A click at `at` on `pane`'s pages view drawn at `viewport`; the typesetter says where a
/// click on a page leads.
pub fn click(
    state: &mut State,
    pane: PaneId,
    at: Point<geom::Pane>,
    viewport: Viewport,
    out: &mut Vec<Effect>,
) {
    let Some(Showing::Pages(text, view, _, of)) = (state.layout.panes().get(pane))
        .and_then(Pane::active_text)
        .map(TextTabs::showing)
    else {
        return;
    };
    let buffer = text.buffer();
    match of {
        PagesOf::Typst => {}
        PagesOf::Latex => {
            let Some((build, main)) =
                (state.latex.build_of(buffer)).zip(state.latex.main_of(buffer))
            else {
                return;
            };
            let Some(shown) = &build.shown else {
                return;
            };
            let stack = shown.stack();
            let Some((page, on)) = view.view.frame(stack, viewport).hit(stack, at) else {
                return;
            };
            let Some(line) = (shown.built(page.index.0))
                .and_then(|built| built.synctex.source(page.index.0, on.x, on.y))
            else {
                return;
            };
            let at = LineColumn {
                line: line.line.saturating_sub(1) as usize,
                column: 0,
            };
            let file = match line.file.strip_prefix(main.root()) {
                Ok(_) => SourceFile::Project(line.file.clone()),
                Err(_) => SourceFile::TexTree(line.file.clone()),
            };
            return match file {
                SourceFile::Project(path) => goto_source(state, pane, path, at, out),
                file @ (SourceFile::Embedded(_)
                | SourceFile::Package(_)
                | SourceFile::TexTree(_)) => state.notice = Some(Notice::OutsideProject { file }),
            };
        }
    }
    let Some(Compiled { stack, .. }) = state.compiles.get(buffer).and_then(|t| t.pages.as_ref())
    else {
        return;
    };
    // Between pages there is nothing to follow.
    let Some((page, on)) = view.view.frame(stack, viewport).hit(stack, at) else {
        return;
    };
    out.push(Effect::Typeset(typeset::Request::Click {
        pane,
        main: state.buffers[buffer].path.clone(),
        at: PagePoint {
            page: page.index.0,
            x: Pt(on.x),
            y: Pt(on.y),
        },
    }));
}

/// The first error, else the first warning, opens at its place.
pub fn status(state: &State, pane: PaneId) -> Option<Status<'_>> {
    let none: &[Diagnostic] = &[];
    let no_warnings: &[Warning] = &[];
    match state.layout.panes().get(pane)?.active_text()?.showing() {
        Showing::Pages(text, _, _, PagesOf::Typst) => {
            let typst = state.compiles.get(text.buffer())?;
            let compiled = typst.pages.as_ref();
            let drawn = match (compiled, &typst.outcome) {
                (Some(_), _) => Drawn::Yes,
                (None, Outcome::Pending) => Drawn::Waiting,
                (None, Outcome::Compiled | Outcome::Failed(_)) => Drawn::No,
            };
            Some(match &typst.outcome {
                Outcome::Failed(errors) => Status::Pages {
                    errors,
                    warnings: no_warnings,
                    drawn,
                    look: Look::Stale,
                },
                Outcome::Pending | Outcome::Compiled => Status::Pages {
                    errors: none,
                    warnings: compiled.map_or(no_warnings, |compiled| &compiled.warnings),
                    drawn,
                    look: Look::Current,
                },
            })
        }
        Showing::Pages(text, _, _, PagesOf::Latex) => {
            match (
                &state.latex.tree,
                &state.latex.mains.get(text.buffer())?.main,
            ) {
                (_, MainOf::Unknown) => return Some(Status::NoMain),
                (_, MainOf::Unusable(bad)) => return Some(Status::Unusable(bad)),
                (_, MainOf::Ambiguous(mains)) => return Some(Status::Ambiguous(mains)),
                (_, MainOf::Finding) => return Some(Status::Finding),
                (TreeState::Installing(progress), MainOf::Found(_)) => {
                    return Some(Status::Installing(*progress));
                }
                (
                    TreeState::Unknown | TreeState::Ready | TreeState::Failed(_),
                    MainOf::Found(_),
                ) => {}
            }
            let build = state.latex.build_of(text.buffer())?;
            let drawn = match (&build.shown, &build.outcome) {
                (Some(_), _) => Drawn::Yes,
                (None, latex::Outcome::Pending) => Drawn::Waiting,
                (None, latex::Outcome::Built | latex::Outcome::Failed(_)) => Drawn::No,
            };
            Some(match (&build.outcome, &build.shown) {
                (latex::Outcome::Failed(errors), _) => Status::Pages {
                    errors,
                    warnings: no_warnings,
                    drawn,
                    look: Look::Stale,
                },
                (latex::Outcome::Pending | latex::Outcome::Built, Some(shown)) => Status::Pages {
                    errors: &shown.latest().errors,
                    warnings: &shown.latest().warnings,
                    drawn,
                    look: Look::Current,
                },
                (latex::Outcome::Pending | latex::Outcome::Built, None) => Status::Pages {
                    errors: none,
                    warnings: no_warnings,
                    drawn,
                    look: Look::Current,
                },
            })
        }
        Showing::Source(_) | Showing::Diff(..) | Showing::Document(..) => None,
    }
}

pub fn goto_diagnostic(state: &mut State, pane: PaneId, out: &mut Vec<Effect>) {
    let first = match status(state, pane) {
        Some(Status::Pages {
            errors: [first, ..],
            ..
        })
        | Some(Status::Pages {
            errors: [],
            warnings:
                [
                    Warning {
                        diagnostic: first, ..
                    },
                    ..,
                ],
            ..
        }) => first,
        Some(
            Status::Pages {
                errors: [],
                warnings: [],
                ..
            }
            | Status::NoMain
            | Status::Finding
            | Status::Ambiguous(_)
            | Status::Unusable(_)
            | Status::Installing(_),
        )
        | None => {
            return;
        }
    };
    let (path, at) = match &first.origin {
        Origin::Span {
            file: SourceFile::Project(path),
            start,
            ..
        } => (path.clone(), *start),
        Origin::Span {
            file: file @ (SourceFile::Embedded(_) | SourceFile::Package(_) | SourceFile::TexTree(_)),
            ..
        } => {
            return state.notice = Some(Notice::OutsideProject { file: file.clone() });
        }
        Origin::Detached => return,
    };
    goto_source(state, pane, path, at, out);
}

/// Opens `path` in `pane` with the cursor at `at`: as source, or beside its rendering in a split.
pub fn goto_source(
    state: &mut State,
    pane: PaneId,
    path: std::path::PathBuf,
    at: LineColumn,
    out: &mut Vec<Effect>,
) {
    let arrive = match state
        .layout
        .panes()
        .get(pane)
        .and_then(Pane::active_text)
        .map(TextTabs::shown)
    {
        Some(Shown::Split) => Arrive::In(Shown::Split),
        Some(Shown::Source | Shown::Diff | Shown::Render) | None => Arrive::In(Shown::Source),
    };
    panes::focus_pane(state, pane);
    crate::apply::open(
        state,
        path,
        arrive,
        Some(Target::Position(Position {
            line: at.line,
            column: at.column,
        })),
        OpenAs::Permanent,
        out,
    );
}
