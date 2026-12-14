use std::path::PathBuf;
use std::sync::Arc;

use ink::text::Fonts;
use library::Markup;
use reader::pdf::Document;

use crate::drawing::{InkTabs, Notes, PdfFile, PdfId};
use crate::file::Opened;
use crate::job::{Job, PdfWrite, PdfWriting};
use crate::project::path::RelPath;
use crate::view::tab::Tab;
use crate::{Effect, State};
use model::history::Revision;
use std::time::SystemTime;

pub fn write(file: PdfId, pdf: &PdfFile, fonts: &Fonts, how: PdfWriting) -> Job {
    Job::WritePdf(PdfWrite {
        path: pdf.ink.file.path.to_path_buf(),
        file,
        revision: pdf.ink.edited.revision(),
        on_disk: pdf.on_disk().clone(),
        ink: pdf.ink.edited.get().clone(),
        fonts: fonts.clone(),
        how,
    })
}

pub fn saved(
    state: &mut State,
    file: PdfId,
    revision: Revision,
    how: PdfWriting,
    on_disk: Arc<Document>,
    mtime: SystemTime,
    out: &mut Vec<Effect>,
) {
    let State {
        pdfs,
        layout,
        tree,
        project,
        ..
    } = state;
    let Some(pdf) = pdfs.get_mut(file) else {
        return;
    };
    match how {
        PdfWriting::Save => pdf.saved(on_disk.clone(), revision, mtime),
        PdfWriting::Flatten => {
            pdf.flattened(on_disk.clone(), mtime);
            for (_, pane) in layout.panes_mut() {
                for item in pane.items_mut() {
                    match &mut item.tab {
                        Tab::Ink(tabs @ InkTabs::Pdf(_)) if tabs.opened() == Opened::Pdf(file) => {
                            tabs.reloaded()
                        }
                        Tab::Ink(_)
                        | Tab::Text(_)
                        | Tab::Image(_)
                        | Tab::Book(_)
                        | Tab::JsonCanvas(_) => {}
                    }
                }
            }
        }
    }
    let marks: usize = (pdf.ink.edited.get().pages().iter())
        .flat_map(|page| page.marks().iter())
        .map(|marks| marks.len())
        .sum();
    let markup = match (how, marks) {
        (PdfWriting::Flatten, _) | (PdfWriting::Save, 0) => Markup::None,
        (PdfWriting::Save, 1..) => Markup::Unflattened,
    };
    match RelPath::new(project.root.path(), &pdf.ink.file.path) {
        Ok(relative) => match markup {
            Markup::Unflattened => {
                tree.marked_up.insert(relative);
            }
            Markup::None => {
                tree.marked_up.remove(&relative);
            }
        },
        Err(_) => {}
    }
    match &pdf.notes {
        Notes::Listed(listed) => out.push(Effect::Job(Job::Rewritten {
            library: listed.library.clone(),
            document: listed.document,
            written: on_disk,
            markup,
        })),
        Notes::Unlisted(_) => {}
    }
}

pub fn marked_up(state: &mut State, paths: Vec<PathBuf>) {
    let root = state.project.root.path();
    state.tree.marked_up = (paths.iter())
        .filter_map(|path| RelPath::new(root, path).ok())
        .collect();
}
