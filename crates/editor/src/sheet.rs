//! The body of a tab shown as pages fitted to the pane: typst pages and image files, each page
//! drawn as its decoded picture where the shared sheet view puts it.

use std::sync::Arc;

use gpui::{
    App, Bounds, ContentMask, DispatchPhase, Element, ElementId, Entity, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent, Pixels,
    RenderImage, ScrollWheelEvent, Style, Window, fill, point, px, relative,
};
use helix_core::SmallVec;
use model::geom::{Point, Vector};
use model::picture::Picture;
use model::sheet::{Measure, PageIndex, SheetView, Stack, Viewport};
use model::typeset::{PageHash, Svg};
use reader::pdf::Document;
use slotmap::Key as _;
use state::State;
use state::render::latex::Shown;
use state::render::pages::{Look, Status, status};
use state::render::typst::{Compiled, PageSvg};
use state::view::layout::PaneId;
use state::view::sheet::Wheel;
use state::view::sheet::{Sheeted, Stacked};
use state::viewer::ImageFile;

use crate::fonts::hsla;
use crate::page_tiles::{Content, PageOnScreen, TileShown, shown_pages};
use crate::pane_space;
use crate::pictures::{Drawn, cached, decoded, paint_picture};
use crate::rendered::update;
use crate::workspace::{Drag, Workspace};

/// Wheel pixels per doubling of the zoom.
pub const WHEEL_PER_DOUBLING: f32 = 400.0;

pub struct SheetElement {
    pub workspace: Entity<Workspace>,
    pub pane: PaneId,
}

/// Where a sheet's pages come from, with what each kind adds.
pub enum Pages<'a> {
    /// A click on a page goes to its source.
    Typst(&'a Compiled, Look),
    Latex(&'a Shown, &'a [PageHash], Look),
    Image(&'a ImageFile),
}

pub enum Art {
    Picture {
        picture: Option<Picture>,
        before: Option<Picture>,
    },
    Pdf(PageOnScreen),
}

pub enum Painted {
    Picture(Option<Arc<RenderImage>>),
    Tiles(SmallVec<[TileShown; 16]>),
}

impl Pages<'_> {
    pub fn stack(&self) -> &Stack {
        match self {
            Pages::Typst(compiled, _) => &compiled.stack,
            Pages::Latex(shown, ..) => shown.stack(),
            Pages::Image(file) => &file.stack,
        }
    }

    pub fn before(&self, page: PageIndex) -> Option<Picture> {
        match self {
            Pages::Typst(compiled, _) => compiled
                .pages
                .get(page.0)?
                .before
                .as_ref()
                .map(Svg::picture),
            Pages::Latex(..) | Pages::Image(_) => None,
        }
    }

    pub fn picture(&self, page: PageIndex) -> Option<Picture> {
        match self {
            Pages::Typst(compiled, _) => match &compiled.pages.get(page.0)?.svg {
                PageSvg::Ready(svg) => Some(svg.picture()),
                PageSvg::Absent | PageSvg::Pending => None,
            },
            Pages::Latex(..) => None,
            Pages::Image(file) => Some(file.picture()),
        }
    }
}

/// A pane's view of its pages, and the pane as last measured.
pub struct Sheet<'a> {
    pub view: &'a SheetView,
    pub pages: Pages<'a>,
    pub last: Option<Measure>,
}

pub fn sheet(state: &State, pane: PaneId) -> Option<Sheet<'_>> {
    let Sheeted::Pages { view, last, of } = state.layout.panes().get(pane)?.active()?.sheet()?
    else {
        return None;
    };
    let look = match status(state, pane) {
        Some(Status::Pages { look, .. }) => look,
        Some(
            Status::NoMain
            | Status::Finding
            | Status::Ambiguous(_)
            | Status::Unusable(_)
            | Status::Installing(_),
        )
        | None => Look::Current,
    };
    let pages = match of {
        Stacked::Image(id) => Pages::Image(&state.images[id]),
        Stacked::Typst(buffer) => Pages::Typst(state.compiles.get(buffer)?.pages.as_ref()?, look),
        Stacked::Latex(buffer) => {
            let build = state.latex.build_of(buffer)?;
            Pages::Latex(build.shown.as_ref()?, &build.replaced, look)
        }
        Stacked::Paged(_) | Stacked::Pdf(_) => return None,
    };
    Some(Sheet { view, pages, last })
}

pub struct Prepared {
    pub hitbox: Hitbox,
    pub viewport: Viewport,
    pub pages: SmallVec<[PageShown; 4]>,
    pub look: Look,
    pub clicks: Clicks,
}

pub struct PageWanted {
    pub area: Bounds<Pixels>,
    pub art: Art,
}

pub struct PageShown {
    pub area: Bounds<Pixels>,
    pub painted: Painted,
}

/// What a click on a page does.
#[derive(Clone, Copy)]
pub enum Clicks {
    GoToSource,
    Nothing,
}

impl IntoElement for SheetElement {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for SheetElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<Prepared>;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::NamedInteger(
            "sheet".into(),
            self.pane.data().as_ffi(),
        ))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Prepared> {
        let pane = self.pane;
        let viewport = pane_space::viewport(bounds)?;
        (self.workspace.read(cx).areas.surfaces.borrow_mut()).insert(pane, bounds);
        let last = sheet(&self.workspace.read(cx).state, pane)?.last;
        pane_space::report_measure(&self.workspace, pane, viewport, last, window, cx);
        let workspace = self.workspace.read(cx);
        let Sheet { view, pages, .. } = sheet(&workspace.state, pane)?;
        let frame = view.frame(pages.stack(), viewport);
        let shown: SmallVec<[PageWanted; 4]> = (frame.shown(pages.stack()))
            .filter_map(|page| {
                let top = page.to_pane.apply(Point::new(0.0, 0.0));
                let bottom = page
                    .to_pane
                    .apply(Point::new(page.size.width.get(), page.size.height.get()));
                let area = Bounds::from_corners(
                    bounds.origin + point(px(top.x), px(top.y)),
                    bounds.origin + point(px(bottom.x), px(bottom.y)),
                );
                let art = match &pages {
                    Pages::Latex(shown, replaced, _) => {
                        let source = shown.page(page.index.0)?;
                        Art::Pdf(PageOnScreen {
                            document: source.pdf.clone(),
                            page: source.index,
                            content: Content::Hashed {
                                hash: source.hash,
                                before: replaced.get(page.index.0).copied(),
                            },
                            area,
                        })
                    }
                    Pages::Typst(..) | Pages::Image(_) => Art::Picture {
                        picture: pages.picture(page.index),
                        before: pages.before(page.index),
                    },
                };
                Some(PageWanted { area, art })
            })
            .collect();
        let (look, clicks) = match &pages {
            Pages::Typst(_, look) => (*look, Clicks::GoToSource),
            Pages::Latex(_, _, look) => (*look, Clicks::GoToSource),
            Pages::Image(_) => (Look::Current, Clicks::Nothing),
        };
        let (pictures, entity) = (workspace.pictures.clone(), self.workspace.downgrade());
        let page_tiles = workspace.page_tiles.clone();
        // PDF pages fetch their neighbours ahead together; pictures decode one by one.
        let on_screen: SmallVec<[PageOnScreen; 4]> = (shown.iter())
            .filter_map(|wanted| match &wanted.art {
                Art::Pdf(page) => Some(page.clone()),
                Art::Picture { .. } => None,
            })
            .collect();
        let source = |page: usize| match &pages {
            Pages::Latex(shown, replaced, _) => {
                let source = shown.page(page)?;
                let content = Content::Hashed {
                    hash: source.hash,
                    before: replaced.get(page).copied(),
                };
                Some((page, source.pdf.clone(), content))
            }
            Pages::Typst(..) | Pages::Image(_) => None,
        };
        let ends =
            (on_screen.first().zip(on_screen.last())).map(|(first, last)| (first.page, last.page));
        let neighbours: SmallVec<[(usize, Arc<Document>, Content); 2]> = (ends.into_iter())
            .flat_map(|(first, last)| [first.checked_sub(1), Some(last + 1)])
            .flatten()
            .filter_map(source)
            .collect();
        let around = |page: usize| {
            (neighbours.iter())
                .find(|(at, ..)| *at == page)
                .map(|(_, document, content)| (document.clone(), *content))
        };
        let mut tiles =
            (shown_pages(&page_tiles, &entity, &on_screen, bounds, around, window, cx)).into_iter();
        let pages = (shown.into_iter())
            .map(|PageWanted { area, art }| PageShown {
                area,
                painted: match art {
                    Art::Picture { picture, before } => Painted::Picture(
                        (picture.and_then(|picture| {
                            decoded(
                                &pictures,
                                &entity,
                                &Drawn::Picture(picture),
                                area,
                                window,
                                cx,
                            )
                        }))
                        .or_else(|| {
                            before.and_then(|before| cached(&pictures, &Drawn::Picture(before)))
                        }),
                    ),
                    Art::Pdf(_) => Painted::Tiles(tiles.next().unwrap_or_default()),
                },
            })
            .collect();
        Some(Prepared {
            hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
            viewport,
            pages,
            look,
            clicks,
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        prepared: &mut Option<Prepared>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(prepared) = prepared.take() else {
            return;
        };
        let surface = hsla(self.workspace.read(cx).theme.surface);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for PageShown { area, painted } in &prepared.pages {
                window.paint_quad(fill(*area, crate::drawing::solid(model::color::Rgb::WHITE)));
                match painted {
                    Painted::Picture(Some(image)) => paint_picture(*area, image.clone(), window),
                    Painted::Picture(None) => {}
                    Painted::Tiles(tiles) => {
                        for tile in tiles {
                            paint_picture(tile.bounds, tile.image.clone(), window);
                        }
                    }
                }
                match prepared.look {
                    Look::Stale => window.paint_quad(fill(*area, surface.opacity(0.55))),
                    Look::Current => {}
                }
            }
        });
        let (pane, viewport) = (self.pane, prepared.viewport);
        let on_pane = move |position: gpui::Point<Pixels>| pane_space::pane_point(bounds, position);
        match prepared.clicks {
            Clicks::GoToSource => window.on_mouse_event({
                let (workspace, hitbox) = (self.workspace.downgrade(), prepared.hitbox.clone());
                move |event: &MouseDownEvent, phase, window, cx| match (
                    phase,
                    event.button,
                    hitbox.is_hovered(window),
                ) {
                    (DispatchPhase::Bubble, MouseButton::Left, true) => {
                        cx.stop_propagation();
                        let at = on_pane(event.position);
                        update(&workspace, window, cx, |this| {
                            state::render::pages::click(
                                &mut this.state,
                                pane,
                                at,
                                viewport,
                                &mut this.effects,
                            )
                        });
                    }
                    (DispatchPhase::Bubble | DispatchPhase::Capture, ..) => {}
                }
            }),
            Clicks::Nothing => {}
        }
        window.on_mouse_event({
            let (workspace, hitbox) = (self.workspace.downgrade(), prepared.hitbox.clone());
            move |event: &MouseDownEvent, phase, window, cx| match (
                phase,
                event.button,
                hitbox.is_hovered(window),
            ) {
                (DispatchPhase::Bubble, MouseButton::Middle, true) => {
                    let _ = workspace.update(cx, |this, _| {
                        this.drag = Drag::Pan {
                            pane,
                            last: event.position,
                        }
                    });
                }
                (DispatchPhase::Bubble | DispatchPhase::Capture, ..) => {}
            }
        });
        window.on_mouse_event({
            let (workspace, hitbox) = (self.workspace.downgrade(), prepared.hitbox);
            move |event: &ScrollWheelEvent, phase, window, cx| match (
                phase,
                hitbox.is_hovered(window),
            ) {
                (DispatchPhase::Bubble, true) => {
                    cx.stop_propagation();
                    let _ = workspace.update(cx, |this, cx| {
                        let wheel =
                            wheel_of(event, on_pane(event.position), this.fonts.cell.height);
                        state::view::sheet::wheeled(&mut this.state, pane, wheel, viewport);
                        cx.notify();
                    });
                }
                (DispatchPhase::Bubble | DispatchPhase::Capture, _) => {}
            }
        });
    }
}

/// The wheel pans the view, or zooms it about `at` with Ctrl held.
pub fn wheel_of(event: &ScrollWheelEvent, at: Point<model::geom::Pane>, line: Pixels) -> Wheel {
    let delta = event.delta.pixel_delta(line);
    let (x, y) = (f32::from(delta.x), f32::from(delta.y));
    match event.modifiers.control {
        true => Wheel::Zoom {
            at,
            factor: (y / WHEEL_PER_DOUBLING).exp2(),
        },
        false => Wheel::Pan(Vector::new(-x, -y)),
    }
}
