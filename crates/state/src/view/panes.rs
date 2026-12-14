use model::command::{Command, Cycle, Shown, TabCommand, WindowCommand};
use model::config::OpenAs;

use model::notice::Notice;

use model::window::{Axis, Side};

use crate::apply::{Force, apply};
use crate::draft::Edits;
use crate::file::OpenFile;
use crate::file::Opened;
use crate::render::Opening;
use crate::view::layout::TabPane;
use crate::view::layout::{CloseError, Layout, NotInLayout, Pane, PaneId, Tabs};
use crate::view::tab::{NoMode, Tab, TextTabs};
use crate::{Effect, Files, Focus, Overlay, Sidebar, State};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrive {
    AsIs,
    In(Shown),
}

pub fn show(
    state: &mut State,
    pane: PaneId,
    opened: Opened,
    arrive: Arrive,
    open: OpenAs,
) -> &mut Tab {
    let open = match state.is_modified(opened) {
        true => OpenAs::Permanent,
        false => open,
    };
    let now = state.layout.tick();
    let target = state.layout.pane(pane);
    match target.active_text().map(TextTabs::text) {
        Some(view) => state.buffers[view.buffer()].doc.commit(&view.selection),
        None => {}
    }
    let tab = Tab::open(opened, state);
    let preview = (state.layout.pane(pane).tabs.as_ref())
        .and_then(|tabs| tabs.preview().map(|index| tabs.items()[index].tab.opened()));
    let keep = preview.is_some_and(|preview| state.is_modified(preview));
    let target = state.layout.pane(pane);
    let displaced = match &mut target.tabs {
        Some(tabs) => {
            match keep {
                true => tabs.keep(),
                false => {}
            }
            tabs.open(tab, open, now)
        }
        None => {
            target.tabs = Some(Tabs::new(tab, open, now));
            None
        }
    };
    match displaced.map(|item| item.tab.opened()) {
        Some(displaced) => match state.is_modified(displaced) {
            false => state.release(displaced),
            true => {}
        },
        None => {}
    }
    let State {
        layout, buffers, ..
    } = state;
    let tab = (layout.pane(pane).active_mut()).expect("the pane shows the tab it just opened");
    match (arrive, &mut *tab) {
        (Arrive::In(shown), Tab::Text(text)) if shown != text.shown() => {
            let rope = buffers[text.buffer()].doc.text.slice(..);
            let line = rope.char_to_line(text.text().selection.primary().cursor(rope));
            match text.enter(shown, Opening::Line(line)) {
                Ok(()) | Err(NoMode) => {}
            }
        }
        (
            Arrive::In(_) | Arrive::AsIs,
            Tab::Text(_) | Tab::Ink(_) | Tab::Image(_) | Tab::Book(_) | Tab::JsonCanvas(_),
        ) => {}
    }
    tab
}

pub fn close_tab(state: &mut State, pane: PaneId, index: usize, force: Force) {
    let Some(opened) = (state.layout.panes().get(pane))
        .and_then(|target| target.items().get(index))
        .map(|item| item.tab.opened())
    else {
        return;
    };
    let elsewhere = state.shown(opened, Some((pane, index)));
    let modified = state.is_modified(opened);
    match (elsewhere, modified, force) {
        (false, true, Force::No) => {
            state.notice = Some(Notice::UnsavedBuffers { count: 1 });
            return;
        }
        (true, _, _) | (false, false, _) | (false, true, Force::Yes) => {}
    }
    state.layout.remove_tab(pane, index);
    state.release(opened);
}

pub fn touch(layout: &mut Layout) {
    let now = layout.tick();
    match layout.focused_mut().tabs.as_mut() {
        Some(tabs) => tabs.activate(tabs.active(), now),
        None => {}
    }
}

pub fn window(state: &mut State, command: WindowCommand, out: &mut Vec<Effect>) {
    let layout = &mut state.layout;
    match command {
        WindowCommand::Split(axis) => {
            let side = match axis {
                Axis::Row => Side::Right,
                Axis::Column => Side::Down,
            };
            match layout.split_copy(layout.focus(), side) {
                Some(_) => {}
                None => state.notice = Some(Notice::NothingToSplit),
            }
        }
        WindowCommand::Focus(side) => {
            layout.focus_side(side);
        }
        WindowCommand::FocusNext => {
            layout.focus_next();
        }
        WindowCommand::Close => match layout.close(layout.focus()) {
            Ok(()) => {}
            Err(CloseError::LastPane) => apply(state, Command::Quit, out),
            Err(CloseError::NotInLayout) => unreachable!("the focus is a leaf of the layout"),
        },
        WindowCommand::Only => layout.only(),
        WindowCommand::Swap(side) => {
            layout.swap(side);
        }
        WindowCommand::Transpose => layout.transpose(),
        WindowCommand::Resize(resize) => layout.resize(resize),
        WindowCommand::Maximise => layout.toggle_maximise(),
        WindowCommand::MoveTab(side) => match layout.move_tab_to(side) {
            Some(_) => {}
            None => state.notice = Some(Notice::NoBuffer),
        },
        WindowCommand::GotoFile(axis) => {
            let side = match axis {
                Axis::Row => Side::Right,
                Axis::Column => Side::Down,
            };
            match layout.split_copy(layout.focus(), side) {
                Some(_) => crate::project::links::goto_file(state, out),
                None => state.notice = Some(Notice::NothingToSplit),
            }
        }
    }
    touch(&mut state.layout);
    focus_editor(state);
}

pub fn cycle_tab(state: &mut State, cycle: Cycle) {
    let now = state.layout.tick();
    let Some(tabs) = state.layout.focused_mut().tabs.as_mut() else {
        return;
    };
    let (active, count) = (tabs.active(), tabs.items().len());
    let next = match cycle {
        Cycle::Next => (active + 1) % count,
        Cycle::Previous => (active + count - 1) % count,
    };
    tabs.activate(next, now);
}

pub fn tab(state: &mut State, command: TabCommand) {
    let now = state.layout.tick();
    let Some(tabs) = state.layout.focused_mut().tabs.as_mut() else {
        return;
    };
    match command {
        TabCommand::Shift(direction) => tabs.shift(direction, now),
        TabCommand::LastUsed => match tabs.last_used() {
            Some(index) => tabs.activate(index, now),
            None => {}
        },
    }
}

pub fn focus_editor(state: &mut State) {
    state.sidebar = match state.sidebar {
        Sidebar::Files(_) => Sidebar::Files(Files::Editor),
        Sidebar::Changes(_) => Sidebar::Changes(Focus::Editor),
        Sidebar::Hidden => Sidebar::Hidden,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Close {
    Allowed,
    Refused,
}

pub fn request_close(state: &mut State) -> Close {
    let unsaved = (state.buffers.values()).filter(|b| b.is_modified()).count()
        + (state.pageds.values())
            .filter(|file| file.is_modified())
            .count()
        + (state.boards.values())
            .filter(|file| file.is_modified())
            .count()
        + (state.layout.panes().values())
            .flat_map(Pane::items)
            .filter_map(|item| item.tab.drafting())
            .filter(|(draft, _)| draft.edits() == Edits::Unsaved)
            .count();
    match unsaved {
        0 => Close::Allowed,
        count => {
            state.notice = Some(Notice::UnsavedBuffers { count });
            match state.overlay {
                Overlay::Picker(_) => state.overlay = Overlay::None,
                Overlay::None | Overlay::Prompt(_) | Overlay::Confirm(_) => {}
            }
            focus_editor(state);
            Close::Refused
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Single,
    Double,
}

impl Click {
    pub fn of(count: usize) -> Click {
        match count {
            0 | 1 => Click::Single,
            _ => Click::Double,
        }
    }
}

pub fn click_tab(state: &mut State, pane: PaneId, index: usize, click: Click) {
    let now = state.layout.tick();
    let Some(tabs) = (state.layout.find_pane(pane)).and_then(|target| target.tabs.as_mut()) else {
        return;
    };
    tabs.activate(index, now);
    match (click, tabs.preview() == Some(index)) {
        (Click::Double, true) => tabs.keep(),
        (Click::Double, false) | (Click::Single, _) => {}
    }
    state
        .layout
        .set_focus(pane)
        .expect("the pane holds the clicked tab");
    focus_editor(state);
}

pub fn focus_pane(state: &mut State, pane: PaneId) {
    match state.layout.set_focus(pane) {
        Ok(()) => {}
        Err(NotInLayout(_)) => return,
    }
    touch(&mut state.layout);
    focus_editor(state);
}
