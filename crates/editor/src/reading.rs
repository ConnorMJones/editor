use std::borrow::Cow;

use gpui::{
    Context, Div, Hsla, MouseButton, MouseDownEvent, PathBuilder, Window, div, prelude::*, px,
};
use helix_core::SmallVec;
use library::{Comment, TextSpan, Texts};
use model::command::{Annotate, Command, ReadingCommand};
use model::geom::{Affine, Pane};
use model::sheet::PageIndex;
use model::theme::ReaderColors;
use state::apply;
use state::drawing::frame::InkFrame;
use state::drawing::{InkTabs, PdfFile, PdfMode, PdfTab, frame};
use state::reading::{Found, Notes, Reading};
use state::view::tab::Tab;

use crate::drawing::{Screen, trace};
use crate::fonts::hsla;
use crate::workspace::Workspace;

pub type Marks<'a> = SmallVec<[(Cow<'a, TextSpan>, Hsla); 16]>;

#[derive(Clone, Copy)]
pub enum Offer<'a> {
    Selection,
    Highlight(Option<&'a Comment>),
}

impl Offer<'_> {
    pub fn of(reading: &Reading) -> Option<Offer<'_>> {
        match reading {
            Reading::Selected(_) => Some(Offer::Selection),
            Reading::OnHighlight(highlight) => Some(Offer::Highlight(highlight.comment.as_ref())),
            Reading::Idle | Reading::Selecting { .. } | Reading::Writing(_) => None,
        }
    }
}

pub fn marks<'a>(
    colors: &ReaderColors,
    notes: &'a Notes,
    found: &'a Found,
    reading: &Reading,
    texts: &dyn Texts,
) -> Marks<'a> {
    let mut marks = Marks::new();
    match notes {
        Notes::Listed(listed) => marks.extend(
            (listed.notebook.highlights.iter())
                .map(|highlight| (Cow::Borrowed(&highlight.span), hsla(colors.highlight))),
        ),
        Notes::Unlisted(_) => {}
    }
    match found {
        Found::Hits { hits, at, .. } => {
            marks.extend((hits.iter().enumerate()).map(|(index, hit)| {
                let color = match index == *at {
                    true => colors.current_hit,
                    false => colors.hit,
                };
                (Cow::Borrowed(hit), hsla(color))
            }))
        }
        Found::Nothing | Found::Searching { .. } => {}
    }
    marks.extend((reading.shown(texts)).map(|span| (Cow::Owned(span), hsla(colors.selection))));
    marks
}

pub fn popup(workspace: &Workspace, offer: Offer, cx: &mut Context<Workspace>) -> Div {
    let (theme, fonts) = (&workspace.theme, &workspace.fonts);
    let button = |label: &'static str, command: ReadingCommand| {
        div()
            .id(label)
            .px(fonts.ui_size * 0.6)
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(hsla(theme.chrome.hover)))
            .child(label)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    apply::apply(
                        &mut this.state,
                        Command::Reading(command),
                        &mut this.effects,
                    );
                    this.changed(cx);
                }),
            )
    };
    let buttons = div()
        .h(fonts.ui_line * 1.2)
        .flex()
        .items_center()
        .gap(fonts.ui_size * 0.2);
    let (comment, buttons) = match offer {
        Offer::Selection => (
            None,
            buttons
                .child(button(
                    "Highlight",
                    ReadingCommand::Annotate(Annotate::Highlight),
                ))
                .child(button(
                    "Comment",
                    ReadingCommand::Annotate(Annotate::Comment),
                ))
                .child(button("Copy", ReadingCommand::Copy))
                .child(button("Search", ReadingCommand::FindSelection)),
        ),
        Offer::Highlight(comment) => (
            comment,
            buttons
                .child(button(
                    "Edit comment",
                    ReadingCommand::Annotate(Annotate::Comment),
                ))
                .child(button("Delete", ReadingCommand::Annotate(Annotate::Remove))),
        ),
    };
    div()
        .max_w(fonts.ui_size * 28.0)
        .flex()
        .flex_col()
        .px(fonts.ui_size * 0.2)
        .rounded_md()
        .border_1()
        .border_color(hsla(theme.chrome.border))
        .bg(hsla(theme.surface))
        .text_color(hsla(theme.text))
        .text_size(fonts.ui_size)
        .children(comment.map(|comment| {
            div()
                .px(fonts.ui_size * 0.6)
                .py(fonts.ui_size * 0.3)
                .child(comment.line().into_owned())
        }))
        .child(buttons)
}

// The offer over what is picked: beside a PDF selection's last character, under a book's page.
pub fn placed_popup(
    this: &Workspace,
    tab: Option<&Tab>,
    cx: &mut Context<Workspace>,
) -> Option<Div> {
    match tab {
        Some(Tab::Ink(InkTabs::Pdf(tab))) => {
            let file = &this.state.pdfs[tab.file()];
            let shown = match &tab.mode {
                PdfMode::Read(reading) => Offer::of(reading).zip(reading.shown(file.document())),
                PdfMode::Markup => None,
            };
            let corner = shown.as_ref().and_then(|(_, span)| {
                let end = span.end();
                let text = file.document().text(end.part.0)?;
                let last = text.chars.get(end.char.checked_sub(1)?)?;
                Some((model::sheet::PageIndex(end.part.0), last.quad[0]))
            });
            match (shown, corner, tab.hand.last) {
                (Some((offer, _)), Some((page, corner)), Some(measure)) => {
                    let paged = file.ink.edited.get();
                    let frame = frame::paged(paged, &tab.view, measure.viewport);
                    frame.on(page).map(|shown| {
                        let at = shown.to_pane.apply(corner);
                        popup(this, offer, cx)
                            .absolute()
                            .left(px(at.x))
                            .top(px(at.y) + this.fonts.ui_line * 0.3)
                    })
                }
                (_, _, _) => None,
            }
        }
        Some(Tab::Book(tab)) => Offer::of(&tab.reading).map(|offer| {
            div()
                .absolute()
                .bottom(this.fonts.ui_line)
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(popup(this, offer, cx))
        }),
        Some(Tab::Ink(_) | Tab::Text(_) | Tab::Image(_) | Tab::JsonCanvas(_)) | None => None,
    }
}

// Highlights, find hits and the selection over a PDF's text, as the reader shows them.
pub fn paint_pdf_marks(
    workspace: &Workspace,
    file: &PdfFile,
    tab: &PdfTab,
    frame: &InkFrame<'_, PageIndex>,
    to_screen: &Affine<Pane, Screen>,
    window: &mut Window,
) {
    let marked = match &tab.mode {
        PdfMode::Read(reading) => marks(
            &workspace.theme.reader,
            &file.notes,
            &tab.found,
            reading,
            file.document(),
        ),
        PdfMode::Markup => crate::reading::Marks::new(),
    };
    for (span, color) in marked {
        for part in span.parts() {
            let (Some(text), Some(shown)) =
                (file.document().text(part.0), frame.on(PageIndex(part.0)))
            else {
                continue;
            };
            let Some(chars) = span.chars_in(part, &**text) else {
                continue;
            };
            let to_screen = shown.to_pane.then(to_screen);
            let mut path = PathBuilder::fill();
            for char in text.chars.get(chars).unwrap_or_default() {
                trace(&mut path, char.quad.map(|corner| to_screen.apply(corner)));
                path.close();
            }
            match path.build() {
                Ok(path) => window.paint_path(path, color),
                Err(error) => tracing::warn!(%error, "marked text"),
            }
        }
    }
}
