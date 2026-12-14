use std::fs;
use std::path::Path;
use std::sync::Arc;

use model::geom::Point;
use model::latex::Main;
use model::latex::synctex::{BP_PER_PT, SP_PER_PT, SyncTex, parse};
use model::notice::Notice;
use model::sheet::{PageIndex, Stack, Viewport};
use model::typeset::{Diagnostic, Origin, SourceFile};
use model::units::Px;
use reader::pdf::Document;
use state::render::latex::{self, BuildRequest, Built, Done, Request, Shown, Step};
use state::render::pages::{self, Drawn, Look, Status, status};
use state::view::layout::{TabLayout, TabPane};

use crate::harness::Harness;
use crate::pdf::write_pdf;

const ARTICLE: &str = "\\documentclass{article}\n\\begin{document}\nHi\n\\end{document}\n";

fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, Harness) {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let h = Harness::new(dir.path());
    (dir, h)
}

fn main_of(dir: &Path, file: &str) -> Main {
    Main::of(dir.canonicalize().unwrap().join(file)).unwrap()
}

fn builds(h: &Harness) -> Vec<&BuildRequest> {
    (h.latex.iter())
        .filter_map(|request| match request {
            Request::Build(build) => Some(build),
            Request::Forget(_) => None,
        })
        .collect()
}

fn forgotten(h: &Harness) -> Vec<&Main> {
    (h.latex.iter())
        .filter_map(|request| match request {
            Request::Forget(main) => Some(main),
            Request::Build(_) => None,
        })
        .collect()
}

fn answer(h: &mut Harness, step: Step) {
    let last = builds(h)
        .last()
        .map(|build| (build.main.clone(), build.generation));
    let (main, generation) = last.expect("a build was requested");
    h.run(|state, _| {
        latex::finish(
            state,
            Done::Built {
                main,
                generation,
                step,
            },
        )
    });
}

fn built(dir: &Path, errors: Vec<Diagnostic>) -> Built {
    let path = dir.join("out.pdf");
    write_pdf(&path);
    let document = Document::open(Arc::from(fs::read(&path).unwrap())).unwrap();
    Built {
        pages: document.page_hashes(),
        stack: document.pages.clone(),
        pdf: Arc::new(document),
        errors,
        warnings: Vec::new(),
        reads: Vec::new(),
        synctex: SyncTex::default(),
    }
}

fn first_page(built: Built) -> Built {
    Built {
        pages: built.pages[..1].to_vec(),
        stack: Stack::new(built.stack.sizes()[..1].to_vec()).unwrap(),
        ..built
    }
}

fn error(message: &str) -> Diagnostic {
    Diagnostic {
        origin: Origin::Detached,
        message: message.into(),
        hints: Vec::new(),
    }
}

#[test]
fn a_file_with_a_document_class_builds_itself() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let mains: Vec<&Main> = builds(&h).iter().map(|build| &build.main).collect();
    assert_eq!(mains, [&main_of(dir.path(), "main.tex")]);
}

#[test]
fn a_root_line_names_the_main_file() {
    let (dir, mut h) = project(&[
        ("main.tex", ARTICLE),
        (
            "chapters/one.tex",
            "% !TEX root = ../main.tex\nA chapter.\n",
        ),
    ]);
    h.keys(":o chapters/one.tex<ret>zr");
    let mains: Vec<&Main> = builds(&h).iter().map(|build| &build.main).collect();
    assert_eq!(mains, [&main_of(dir.path(), "main.tex")]);
}

#[test]
fn a_file_without_a_class_or_root_says_so() {
    let (_dir, mut h) = project(&[("notes.tex", "Just some text.\n")]);
    h.keys(":o notes.tex<ret>zr");
    assert!(h.latex.is_empty());
    let pane = h.state.layout.focus();
    assert!(matches!(status(&h.state, pane), Some(Status::NoMain)));
}

#[test]
fn built_pages_stay_current_with_errors_and_go_stale_when_a_rebuild_fails() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let pane = h.state.layout.focus();
    let main = main_of(dir.path(), "main.tex");
    assert!(matches!(
        status(&h.state, pane),
        Some(Status::Pages {
            drawn: Drawn::Waiting,
            ..
        })
    ));
    let first = built(dir.path(), vec![error("Undefined control sequence.")]);
    let pages = first.pages.len();
    answer(&mut h, Step::Complete(first));
    match status(&h.state, pane) {
        Some(Status::Pages {
            errors,
            drawn: Drawn::Yes,
            look: Look::Current,
            ..
        }) => {
            assert_eq!(errors.len(), 1)
        }
        _ => panic!("pages are shown with their errors"),
    }
    assert_eq!(
        h.state
            .latex
            .stack(h.state.layout.focused().active_text().unwrap().buffer())
            .map(|stack| stack.sizes().len()),
        Some(pages)
    );
    h.changed(vec![main.file().to_owned()]);
    assert_eq!(
        builds(&h).len(),
        2,
        "a change to the main file builds again"
    );
    answer(&mut h, Step::Failed(vec![error("no PDF")]));
    assert!(matches!(
        status(&h.state, pane),
        Some(Status::Pages {
            drawn: Drawn::Yes,
            look: Look::Stale,
            ..
        })
    ));
}

#[test]
fn a_change_during_a_build_supersedes_it() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let main = main_of(dir.path(), "main.tex");
    h.changed(vec![main.file().to_owned()]);
    assert_eq!(builds(&h).len(), 1, "one build at a time per project");
    let running = builds(&h)[0];
    assert_ne!(
        running.newest.load(std::sync::atomic::Ordering::Relaxed),
        running.generation,
        "the running build is told a newer one is wanted"
    );
    answer(&mut h, Step::Superseded);
    let requests = builds(&h);
    assert_eq!(requests.len(), 2, "the change builds once the first stops");
    assert!(requests[1].generation > requests[0].generation);
}

#[test]
fn a_result_from_an_older_build_is_dropped() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let main = main_of(dir.path(), "main.tex");
    let old = builds(&h)[0].generation;
    h.changed(vec![main.file().to_owned()]);
    answer(&mut h, Step::Superseded);
    let stale = built(dir.path(), Vec::new());
    h.run(|state, _| {
        latex::finish(
            state,
            Done::Built {
                main: main.clone(),
                generation: old,
                step: Step::Complete(stale),
            },
        )
    });
    assert!(
        h.state.latex.builds[&main].shown.is_none(),
        "pages of an older generation never show"
    );
}

#[test]
fn a_new_build_remembers_the_pages_it_replaced() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let main = main_of(dir.path(), "main.tex");
    let first = built(dir.path(), Vec::new());
    let pages = first.pages.clone();
    answer(&mut h, Step::Complete(first));
    assert_eq!(h.state.latex.builds[&main].replaced, Vec::new());
    h.changed(vec![main.file().to_owned()]);
    answer(&mut h, Step::Complete(built(dir.path(), Vec::new())));
    assert_eq!(h.state.latex.builds[&main].replaced, pages);
}

#[test]
fn pages_so_far_show_over_the_previous_build_until_it_completes() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let pane = h.state.layout.focus();
    let main = main_of(dir.path(), "main.tex");
    let previous = built(dir.path(), Vec::new());
    let count = previous.pages.len();
    answer(&mut h, Step::Complete(previous));
    h.changed(vec![main.file().to_owned()]);
    let edited = first_page(built(dir.path(), Vec::new()));
    let edited_pdf = edited.pdf.clone();
    answer(&mut h, Step::PagesSoFar(edited));
    let shown = h.state.latex.builds[&main].shown.as_ref().unwrap();
    assert!(matches!(shown, Shown::Updating { .. }));
    assert_eq!(
        shown.stack().sizes().len(),
        count,
        "later pages keep showing"
    );
    assert!(Arc::ptr_eq(shown.page(0).unwrap().pdf, &edited_pdf));
    assert!(!Arc::ptr_eq(shown.page(1).unwrap().pdf, &edited_pdf));
    assert!(matches!(
        status(&h.state, pane),
        Some(Status::Pages {
            drawn: Drawn::Yes,
            ..
        })
    ));
    answer(&mut h, Step::Complete(built(dir.path(), Vec::new())));
    assert!(matches!(
        h.state.latex.builds[&main].shown,
        Some(Shown::Complete(_))
    ));
}

#[test]
fn typing_in_a_chapter_rebuilds_the_main_with_the_unsaved_text() {
    let (dir, mut h) = project(&[
        ("main.tex", ARTICLE),
        (
            "chapters/one.tex",
            "% !TEX root = ../main.tex\nA chapter.\n",
        ),
    ]);
    h.keys(":o chapters/one.tex<ret>zv");
    answer(&mut h, Step::Complete(built(dir.path(), Vec::new())));
    h.keys("jihello <esc>");
    let requests = builds(&h);
    assert_eq!(requests.len(), 2, "typing rebuilds without a save");
    let chapter = dir.path().canonicalize().unwrap().join("chapters/one.tex");
    let unsaved: Vec<&Path> = (requests[1].unsaved.iter())
        .map(|buffer| buffer.file.as_path())
        .collect();
    assert_eq!(unsaved, [chapter.as_path()]);
    assert_eq!(
        requests[1]
            .cursor
            .as_ref()
            .map(|cursor| cursor.file.as_path()),
        Some(chapter.as_path()),
        "the next checkpoint goes to the cursor's line"
    );
}

#[test]
fn scrolling_does_not_rebuild() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    answer(&mut h, Step::Complete(built(dir.path(), Vec::new())));
    h.keys("jjjk");
    assert_eq!(builds(&h).len(), 1);
}

#[test]
fn two_projects_build_separately() {
    let (dir, mut h) = project(&[("a/main.tex", ARTICLE), ("b/main.tex", ARTICLE)]);
    h.keys(":o a/main.tex<ret>zr<C-w>v:o b/main.tex<ret>zr");
    let mut mains: Vec<&Main> = builds(&h).iter().map(|build| &build.main).collect();
    mains.sort_by_key(|main| main.file().to_owned());
    assert_eq!(
        mains,
        [
            &main_of(dir.path(), "a/main.tex"),
            &main_of(dir.path(), "b/main.tex")
        ]
    );
}

#[test]
fn source_mode_keeps_the_project_without_building() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let main = main_of(dir.path(), "main.tex");
    answer(&mut h, Step::Complete(built(dir.path(), Vec::new())));
    h.keys("zsihello <esc>");
    assert_eq!(builds(&h).len(), 1, "a hidden preview does not build");
    assert!(
        forgotten(&h).is_empty(),
        "the session stays for a quick return"
    );
    assert!(h.state.latex.builds.contains_key(&main));
    h.keys("zr");
    assert_eq!(
        builds(&h).len(),
        2,
        "showing the preview again builds the edit"
    );
}

#[test]
fn closing_the_last_tab_forgets_the_project() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let main = main_of(dir.path(), "main.tex");
    answer(&mut h, Step::Complete(built(dir.path(), Vec::new())));
    h.keys(":bc<ret>");
    assert_eq!(forgotten(&h), [&main]);
    assert!(!h.state.latex.builds.contains_key(&main));
}

#[test]
fn closing_during_a_build_forgets_after_its_result() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let main = main_of(dir.path(), "main.tex");
    h.keys(":bc<ret>");
    assert!(
        forgotten(&h).is_empty(),
        "the running build keeps its session"
    );
    answer(&mut h, Step::Complete(built(dir.path(), Vec::new())));
    h.keys("<esc>");
    assert_eq!(forgotten(&h), [&main]);
}

#[test]
fn a_chapter_finds_the_document_that_inputs_it() {
    let (dir, mut h) = project(&[
        (
            "main.tex",
            "\\documentclass{article}\n\\begin{document}\n\\input{chapters/one}\n\\end{document}\n",
        ),
        ("chapters/one.tex", "A chapter.\n"),
    ]);
    h.keys(":o chapters/one.tex<ret>zr");
    let mains: Vec<&Main> = builds(&h).iter().map(|build| &build.main).collect();
    assert_eq!(mains, [&main_of(dir.path(), "main.tex")]);
}

#[test]
fn a_chapter_in_two_documents_names_both() {
    let (dir, mut h) = project(&[
        (
            "thesis.tex",
            "\\documentclass{book}\n\\begin{document}\n\\include{shared}\n\\end{document}\n",
        ),
        (
            "slides.tex",
            "\\documentclass{beamer}\n\\begin{document}\n\\input{shared}\n\\end{document}\n",
        ),
        ("shared.tex", "Shared text.\n"),
    ]);
    h.keys(":o shared.tex<ret>zr");
    assert!(builds(&h).is_empty(), "an ambiguous chapter builds nothing");
    let pane = h.state.layout.focus();
    let root = dir.path().canonicalize().unwrap();
    match status(&h.state, pane) {
        Some(Status::Ambiguous(mains)) => {
            assert_eq!(mains, [root.join("slides.tex"), root.join("thesis.tex")])
        }
        _ => panic!("the status names both documents"),
    }
}

#[test]
fn a_root_line_chooses_between_documents() {
    let (dir, mut h) = project(&[
        (
            "thesis.tex",
            "\\documentclass{book}\n\\begin{document}\n\\include{shared}\n\\end{document}\n",
        ),
        (
            "slides.tex",
            "\\documentclass{beamer}\n\\begin{document}\n\\input{shared}\n\\end{document}\n",
        ),
        ("shared.tex", "% !TEX root = thesis.tex\nShared text.\n"),
    ]);
    h.keys(":o shared.tex<ret>zr");
    let mains: Vec<&Main> = builds(&h).iter().map(|build| &build.main).collect();
    assert_eq!(mains, [&main_of(dir.path(), "thesis.tex")]);
}

#[test]
fn a_subfile_builds_the_document_it_names() {
    let (dir, mut h) = project(&[
        ("main.tex", ARTICLE),
        (
            "parts/one.tex",
            "\\documentclass[../main.tex]{subfiles}\n\\begin{document}\nA part.\n\\end{document}\n",
        ),
    ]);
    h.keys(":o parts/one.tex<ret>zr");
    let mains: Vec<&Main> = builds(&h).iter().map(|build| &build.main).collect();
    assert_eq!(mains, [&main_of(dir.path(), "main.tex")]);
}

#[test]
fn a_new_input_is_found_once_the_document_changes() {
    let (dir, mut h) = project(&[("main.tex", ARTICLE), ("later.tex", "Later text.\n")]);
    h.keys(":o later.tex<ret>zr");
    let pane = h.state.layout.focus();
    assert!(matches!(status(&h.state, pane), Some(Status::NoMain)));
    let main = dir.path().join("main.tex");
    fs::write(
        &main,
        "\\documentclass{article}\n\\begin{document}\n\\input{later}\n\\end{document}\n",
    )
    .unwrap();
    h.changed(vec![main.canonicalize().unwrap()]);
    let mains: Vec<&Main> = builds(&h).iter().map(|build| &build.main).collect();
    assert_eq!(mains, [&main_of(dir.path(), "main.tex")]);
}

const TWO_PAGES: &str =
    "\\documentclass{article}\n\\begin{document}\nHi\n\\newpage\nThere\n\\end{document}\n";

fn project_file(path: &Path) -> SourceFile {
    SourceFile::Project(path.to_owned())
}

fn synced(dir: &Path, main: &Main, classify: fn(&Path) -> SourceFile) -> Built {
    let sp = |bp: f32| (bp / BP_PER_PT * SP_PER_PT) as i64;
    let line = |page: usize, line: u32, y: f32| {
        let (x, y, width, height) = (sp(72.0), sp(y), sp(300.0), sp(8.0));
        format!("{{{page}\n(1,{line}:{x},{y}:{width},{height},0\nx1,{line}:{x},{y}\n)\n}}{page}\n")
    };
    let text = format!(
        "SyncTeX Version:1\nInput:1:{}\nUnit:1\nContent:\n{}{}",
        main.file().display(),
        line(1, 3, 100.0),
        line(2, 5, 300.0)
    );
    Built {
        synctex: parse(&text, classify),
        ..built(dir, Vec::new())
    }
}

#[test]
fn split_pages_follow_the_cursor_to_its_line() {
    let (dir, mut h) = project(&[("main.tex", TWO_PAGES)]);
    h.keys(":o main.tex<ret>zv");
    let pane = h.state.layout.focus();
    let main = main_of(dir.path(), "main.tex");
    answer(
        &mut h,
        Step::Complete(synced(dir.path(), &main, project_file)),
    );
    h.keys("5gg");
    let centre = h.state.layout.pages(pane).unwrap().1.view.centre;
    assert_eq!(centre.page.0, 1);
    assert!((centre.at.y - 300.0).abs() < 0.01, "{centre:?}");
    h.keys("3gg");
    let centre = h.state.layout.pages(pane).unwrap().1.view.centre;
    assert_eq!(centre.page.0, 0);
}

#[test]
fn a_click_on_the_pages_opens_the_line_that_drew_it() {
    let (dir, mut h) = project(&[("main.tex", TWO_PAGES)]);
    h.keys(":o main.tex<ret>zr");
    let pane = h.state.layout.focus();
    let main = main_of(dir.path(), "main.tex");
    answer(
        &mut h,
        Step::Complete(synced(dir.path(), &main, project_file)),
    );
    let viewport = Viewport::new(Px(600.0), Px(800.0)).unwrap();
    let view = h.state.layout.pages(pane).unwrap().1.view;
    let stack = h.state.latex.builds[&main].shown.as_ref().unwrap().stack();
    let at = (view
        .frame(stack, viewport)
        .page(stack, PageIndex(0))
        .to_pane)
        .apply(Point::new(150.0, 97.0));
    h.run(|state, out| pages::click(state, pane, at, viewport, out));
    assert_eq!(h.focused_path(), Some(main.file().to_owned()));
    assert_eq!(h.cursor_line(), 2, "line 3 drew the text under the click");
}

#[test]
fn a_click_on_text_from_the_tex_tree_says_it_is_outside_the_project() {
    let (dir, mut h) = project(&[("main.tex", TWO_PAGES)]);
    h.keys(":o main.tex<ret>zr");
    let pane = h.state.layout.focus();
    let main = main_of(dir.path(), "main.tex");
    let tree = |path: &Path| SourceFile::TexTree(path.to_owned());
    answer(&mut h, Step::Complete(synced(dir.path(), &main, tree)));
    let viewport = Viewport::new(Px(600.0), Px(800.0)).unwrap();
    let view = h.state.layout.pages(pane).unwrap().1.view;
    let stack = h.state.latex.builds[&main].shown.as_ref().unwrap().stack();
    let at = (view
        .frame(stack, viewport)
        .page(stack, PageIndex(0))
        .to_pane)
        .apply(Point::new(150.0, 97.0));
    h.run(|state, out| pages::click(state, pane, at, viewport, out));
    assert!(matches!(
        h.state.notice,
        Some(Notice::OutsideProject {
            file: SourceFile::TexTree(_)
        })
    ));
}

#[test]
fn a_build_that_fails_without_a_message_still_says_it_failed() {
    let (_dir, mut h) = project(&[("main.tex", ARTICLE)]);
    h.keys(":o main.tex<ret>zr");
    let pane = h.state.layout.focus();
    answer(&mut h, Step::Failed(Vec::new()));
    match status(&h.state, pane) {
        Some(Status::Pages {
            errors: [only],
            look: Look::Stale,
            ..
        }) => assert!(!only.message.is_empty()),
        _ => panic!("a failure shows one error"),
    }
}
