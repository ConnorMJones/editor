use crate::Effect;
use crate::State;
use crate::insert;
use crate::insert::ImageFrom;
use crate::project::path::RelPath;
use crate::view::layout::DropOn;
use crate::view::layout::NotInLayout;
use crate::view::layout::PaneId;
use crate::view::layout::Place;
use crate::view::layout::Zone;
use crate::view::panes::Arrive;
use crate::view::panes::focus_editor;
use crate::view::panes::touch;
use crate::view::tab::Tab;
use model::config::OpenAs;
use model::notice::Notice;
use std::path::PathBuf;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dragged {
    File { file: RelPath, arrive: Arrive },
    Outside(PathBuf),
    Tab { pane: PaneId, index: usize },
}

pub fn dropped(state: &mut State, dragged: Dragged, on: DropOn, out: &mut Vec<Effect>) {
    match dragged {
        Dragged::Tab { pane: from, index } => {
            let to = match on {
                DropOn::Pane {
                    pane,
                    zone: Zone::Centre(_),
                } => Place::Into { pane, at: None },
                DropOn::Pane {
                    pane,
                    zone: Zone::Edge(side),
                } => Place::Beside { pane, side },
                DropOn::Tabs { pane, at } => Place::Into { pane, at: Some(at) },
            };
            match state.layout.move_tab(from, index, to) {
                Some(_) => {
                    touch(&mut state.layout);
                    focus_editor(state);
                }
                None => {}
            }
        }
        Dragged::File { file, arrive } => {
            let path = file.to_path(state.project.root.path());
            dropped_file(state, path, arrive, on, out)
        }
        Dragged::Outside(path) => dropped_file(state, path, Arrive::AsIs, on, out),
    }
}

fn dropped_file(
    state: &mut State,
    path: PathBuf,
    arrive: Arrive,
    on: DropOn,
    out: &mut Vec<Effect>,
) {
    let (into, point) = match on {
        DropOn::Pane {
            pane,
            zone: Zone::Edge(side),
        } => (state.layout.split_copy(pane, side).unwrap_or(pane), None),
        DropOn::Pane {
            pane,
            zone: Zone::Centre(point),
        } => (pane, Some(point)),
        DropOn::Tabs { pane, .. } => (pane, None),
    };
    match state.layout.set_focus(into) {
        Ok(()) => {}
        Err(NotInLayout(_)) => return,
    }
    focus_editor(state);
    match (point, state.layout.focused().active()) {
        (Some(point), Some(Tab::JsonCanvas(_))) => {
            match crate::json_canvas::drop_file(state, into, path, point, out) {
                Ok(()) => {}
                Err(refused) => state.notice = Some(refused),
            }
            return;
        }
        (Some(_) | None, _) => {}
    }
    let image = (point.zip(ImageFrom::file(path.clone()).ok()))
        .map(|(point, image)| insert::into_focused(state, Some(point)).map(|into| (into, image)));
    match image {
        Some(Ok((into, image))) => insert::insert(state, into, image, out),
        Some(Err(Notice::NoImagesHere)) | None => {
            crate::apply::open(state, path, arrive, None, OpenAs::Permanent, out)
        }
        Some(Err(notice)) => state.notice = Some(notice),
    }
}
