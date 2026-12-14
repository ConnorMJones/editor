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
use model::typeset::{Diagnostic, Jump, LineColumn, Origin, SourceFile, Warning};
use slotmap::SecondaryMap;

use crate::file::Target;
use crate::project::Project;
use crate::render::latex::{MainOf, TreeState};
use crate::render::typst::{self, Compiled, PageSvg, Typst};
use crate::render::{Opening, Rendering, step};
use crate::text::buffer::BufferId;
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

pub enum Follow<'a> {
    Line(usize),
    Cursor(&'a mut Option<PagesSeen>),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Done,
    // The last good pages stay shown.
    Failed(Errors),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Errors(Vec<Diagnostic>); // private: never empty. A failure always has a first error to show.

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
    // Pages beside the source follow its cursor once per line it moves to. A wait for a line comes first.
    pub fn follow<'a>(
        &self,
        beside: BesideMut<'a, PagesSeen>,
        cursor: usize,
    ) -> Option<Follow<'a>> {
        match (self.locating, beside) {
            (Locating::Line(line), _) => Some(Follow::Line(line)),
            (Locating::Settled, BesideMut::Source(Some(seen), _)) if seen.cursor == cursor => None,
            (Locating::Settled, BesideMut::Source(seen, _)) => Some(Follow::Cursor(seen)),
            (Locating::Settled, BesideMut::Alone) => None,
        }
    }

    /// Centres the view on `at`, which settles a wait for a line.
    pub fn show(&mut self, at: Spot) {
        self.view.centre = at;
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
    typst::request_pages(compiles, buffers, root.path(), &wanted, out);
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
                    out.push(Effect::Typeset(typst::Request::Page {
                        buffer,
                        main: buffers[buffer].file.path.to_path_buf(),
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
        let wanted = match &typst.pages {
            None => None,
            Some(_) => view.follow(beside, cursor),
        };
        // The cursor counts as seen once its lookup starts.
        match (wanted, typst.locate) {
            (Some(follow), Busy::Idle) => {
                typst.locate = Busy::Running;
                let byte = match follow {
                    Follow::Line(line) => doc.text.line_to_byte(line.min(doc.text.len_lines() - 1)),
                    Follow::Cursor(_) => rope.char_to_byte(at),
                };
                follow.seen(cursor);
                out.push(Effect::Typeset(typst::Request::Locate {
                    buffer,
                    main: buffers[buffer].file.path.to_path_buf(),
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
            let Some(build) = state.latex.build_of(buffer) else {
                return;
            };
            let Some(shown) = &build.shown else {
                return;
            };
            let stack = shown.stack();
            let Some((page, on)) = view.view.frame(stack, viewport).hit(stack, at) else {
                return;
            };
            let Some(found) =
                (shown.built(page.index.0)).and_then(|built| built.synctex.source(page.index, on))
            else {
                return;
            };
            return jump(state, pane, found, out);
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
    out.push(Effect::Typeset(typst::Request::Click {
        pane,
        main: state.buffers[buffer].file.path.to_path_buf(),
        at: Spot {
            page: page.index,
            at: on,
        },
    }));
}

/// The first error, else the first warning, opens at its place.
pub fn status(state: &State, pane: PaneId) -> Option<Status<'_>> {
    match state.layout.panes().get(pane)?.active_text()?.showing() {
        Showing::Pages(text, _, _, PagesOf::Typst) => {
            let typst = state.compiles.get(text.buffer())?;
            let shown = (typst.pages.as_ref()).map(|compiled| (&[][..], &compiled.warnings[..]));
            Some(pages_status(&typst.outcome, shown))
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
            let shown = (build.shown.as_ref())
                .map(|shown| (&shown.latest().errors[..], &shown.latest().warnings[..]));
            Some(pages_status(&build.outcome, shown))
        }
        Showing::Source(_) | Showing::Diff(..) | Showing::Document(..) => None,
    }
}

// A failed run greys the pages it left. Otherwise the shown pages say what they hold.
fn pages_status<'a>(
    outcome: &'a Outcome,
    shown: Option<(&'a [Diagnostic], &'a [Warning])>,
) -> Status<'a> {
    let drawn = match (shown, outcome) {
        (Some(_), _) => Drawn::Yes,
        (None, Outcome::Pending) => Drawn::Waiting,
        (None, Outcome::Done | Outcome::Failed(_)) => Drawn::No,
    };
    match (outcome, shown) {
        (Outcome::Failed(errors), _) => Status::Pages {
            errors: errors.all(),
            warnings: &[],
            drawn,
            look: Look::Stale,
        },
        (Outcome::Pending | Outcome::Done, Some((errors, warnings))) => Status::Pages {
            errors,
            warnings,
            drawn,
            look: Look::Current,
        },
        (Outcome::Pending | Outcome::Done, None) => Status::Pages {
            errors: &[],
            warnings: &[],
            drawn,
            look: Look::Current,
        },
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
    match &first.origin {
        Origin::Span { file, start, .. } => {
            let found = Jump::Source {
                file: file.clone(),
                at: *start,
            };
            jump(state, pane, found, out)
        }
        Origin::Detached => {}
    }
}

// Where a click or a diagnostic leads: a source line, a link, or another place in the pages.
pub fn jump(state: &mut State, pane: PaneId, to: Jump, out: &mut Vec<Effect>) {
    match to {
        Jump::Source {
            file: SourceFile::Project(path),
            at,
        } => goto_source(state, pane, path, at, out),
        Jump::Source {
            file: file @ (SourceFile::Embedded(_) | SourceFile::Package(_) | SourceFile::TexTree(_)),
            ..
        } => state.notice = Some(Notice::OutsideProject { file }),
        Jump::Url(url) => out.push(Effect::OpenUrl(url)),
        Jump::Page(at) => match state.layout.pages_mut(pane) {
            Some((_, view, _)) => view.show(at),
            None => {}
        },
    }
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
        Some(Target::Position(at)),
        OpenAs::Permanent,
        out,
    );
}

impl Errors {
    // An empty list stands for one detached error that says `otherwise`.
    pub fn of(errors: Vec<Diagnostic>, otherwise: &str) -> Errors {
        match errors.len() {
            0 => Errors(vec![Diagnostic {
                origin: Origin::Detached,
                message: otherwise.to_owned(),
                hints: Vec::new(),
            }]),
            _ => Errors(errors),
        }
    }

    pub fn all(&self) -> &[Diagnostic] {
        &self.0
    }

    pub fn first(&self) -> &Diagnostic {
        &self.0[0]
    }
}

impl Follow<'_> {
    // The line the pages go to, with the cursor on `cursor` marked as seen.
    pub fn seen(self, cursor: usize) -> usize {
        match self {
            Follow::Line(line) => line,
            Follow::Cursor(seen) => {
                *seen = Some(PagesSeen { cursor });
                cursor
            }
        }
    }
}
