use gpui::{
    Bounds, Context, Div, ElementId, MouseButton, MouseDownEvent, Pixels, Window, canvas, div,
    fill, point, prelude::*, px, size,
};
use model::scroll_bar::{OnTrack, Thumb};
use model::theme::EditorColors;
use model::units::Px;
use slotmap::Key as _;
use state::view::draws::{self, Part};
use state::view::layout::PaneId;

use crate::fonts::hsla;
use crate::workspace::{Drag, Workspace};

pub const WIDTH: Pixels = px(model::scroll_bar::WIDTH.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bar {
    Pane(PaneId),
    Text(PaneId, Part),
}

#[derive(Clone, Copy, Debug)]
pub struct Track {
    pub bounds: Bounds<Pixels>,
    pub on: OnTrack,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Free,
    Dragged,
}

pub fn on_track(thumb: Thumb, track: Bounds<Pixels>) -> Option<OnTrack> {
    OnTrack::of(thumb, Px(f32::from(track.size.height)))
}

pub fn along(track: Bounds<Pixels>, y: Pixels) -> f32 {
    (y - track.origin.y) / track.size.height
}

pub fn held(workspace: &Workspace, bar: Bar) -> Held {
    match workspace.drag {
        Drag::ScrollThumb { bar: dragged, .. } if dragged == bar => Held::Dragged,
        Drag::ScrollThumb { .. }
        | Drag::Idle
        | Drag::Title
        | Drag::Sidebar
        | Drag::Divider { .. }
        | Drag::Split { .. }
        | Drag::Pan { .. }
        | Drag::Pane { .. } => Held::Free,
    }
}

pub fn paint(
    window: &mut Window,
    track: Bounds<Pixels>,
    on: OnTrack,
    held: Held,
    colors: &EditorColors,
) {
    window.paint_quad(fill(track, hsla(colors.scrollbar_track)));
    let thumb = match held {
        Held::Free => colors.scrollbar_thumb,
        Held::Dragged => colors.scrollbar_thumb_dragged,
    };
    window.paint_quad(fill(
        Bounds::new(
            point(
                track.origin.x,
                track.origin.y + track.size.height * on.shown_top,
            ),
            size(track.size.width, track.size.height * on.shown_length),
        ),
        hsla(thumb),
    ));
}

pub fn press(workspace: &mut Workspace, bar: Bar, y: Pixels) {
    let Some(track) = workspace.areas.scroll_bars.borrow().get(&bar).copied() else {
        return;
    };
    let along = along(track.bounds, y);
    let grab = track.on.grab(along);
    seek(workspace, bar, track.on, along - grab);
    workspace.drag = Drag::ScrollThumb { bar, grab };
}

pub fn seek(workspace: &mut Workspace, bar: Bar, on: OnTrack, along: f32) {
    match bar {
        Bar::Pane(pane) => match workspace.rendered.get(pane) {
            Some(list) => match list.at_fraction(on.top_at(along)) {
                Some(at) => crate::rendered::report(&mut workspace.state, pane, list.shows, at),
                None => {}
            },
            None => state::view::sheet::seek(&mut workspace.state, pane, on.top_at(along)),
        },
        Bar::Text(pane, part) => {
            let lines = draws::drawing(&workspace.state, pane, part).lines;
            let line = on.index_at(along, lines);
            state::view::scroll::scroll_to_line(&mut workspace.state, pane, line);
        }
    }
}

pub fn pane_bar(workspace: &Workspace, pane: PaneId, cx: &mut Context<Workspace>) -> Option<Div> {
    let thumb = match workspace.rendered.get(pane) {
        Some(list) => list.thumb(),
        None => state::view::sheet::thumb(&workspace.state, pane),
    }?;
    let bar = Bar::Pane(pane);
    let held = held(workspace, bar);
    let colors = workspace.theme.editor;
    let areas = workspace.areas.clone();
    Some(
        div()
            .absolute()
            .top_0()
            .right_0()
            .h_full()
            .w(WIDTH)
            .child(
                canvas(
                    move |bounds, _, _| {
                        let on = on_track(thumb, bounds);
                        match on {
                            Some(on) => {
                                areas
                                    .scroll_bars
                                    .borrow_mut()
                                    .insert(bar, Track { bounds, on });
                            }
                            None => {}
                        }
                        (bounds, on)
                    },
                    move |_, (bounds, on), window, _| match on {
                        Some(on) => paint(window, bounds, on, held, &colors),
                        None => {}
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .id(ElementId::NamedInteger(
                        "scroll-bar".into(),
                        pane.data().as_ffi(),
                    ))
                    .absolute()
                    .size_full()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            press(this, bar, event.position.y);
                            this.changed(cx);
                        }),
                    ),
            ),
    )
}
