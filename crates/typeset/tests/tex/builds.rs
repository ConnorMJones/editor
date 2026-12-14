use std::path::Path;
use std::sync::Arc;

use model::geom::Point;
use model::latex::fork::PageCount;
use model::latex::{Engine, Main};
use model::sheet::PageIndex;
use model::typeset::PageHash;
use model::typeset::{Jump, LineColumn, SourceFile};
use reader::pdf::Document;
use typeset::latex::build::{self, BuildEvent, EngineSession, Job, Outcome, Output, UnsavedText};
use typeset::latex::fork::{BuildFolder, Still};

use crate::fork::{PAPER, prose};
use crate::tex;

pub const FORWARD: &str = "See Section~\\ref{sec:last} first. ";

pub fn job(root: &Path, unsaved: Vec<UnsavedText>, visible: Option<PageCount>) -> Job {
    Job {
        main: Main::of(root.join("main.tex")).unwrap(),
        default: Engine::PdfTex,
        out: BuildFolder::new(root.join("out")).unwrap(),
        unsaved,
        cursor: None,
        visible,
    }
}

pub fn run(job: &Job, session: &mut Option<EngineSession>, events: &mut Vec<BuildEvent>) -> Output {
    let tex = tex();
    let built = build::build(
        &tex.tree,
        &tex.programs,
        &tex.library,
        session,
        job,
        &mut || Still::Wanted,
        &mut |event| events.push(event),
    );
    match built.expect("the build runs") {
        Outcome::Built(output) => output,
        Outcome::Failed(report) => panic!("the build fails: {:?}", report.errors),
        Outcome::Missing(wanted) => panic!("the corpus misses {wanted:?}"),
        Outcome::Superseded => unreachable!("nothing supersedes a test build"),
    }
}

pub fn hashes(pdf: &[u8]) -> Vec<PageHash> {
    Document::open(Arc::from(pdf)).unwrap().page_hashes()
}

#[test]
fn a_forward_reference_reruns_until_it_settles() {
    let dir = tempfile::tempdir().unwrap();
    let paper = prose(PAPER, 12)
        .replace(
            "\\section{Conclusion}",
            "\\section{Conclusion}\\label{sec:last}",
        )
        .replace(
            "\\section{Introduction}\\label{sec:intro}\n",
            &format!("\\section{{Introduction}}\\label{{sec:intro}}\n{FORWARD}"),
        );
    std::fs::write(dir.path().join("main.tex"), paper).unwrap();
    let job = job(dir.path(), Vec::new(), None);
    let (mut session, mut events) = (None, Vec::new());
    let first = run(&job, &mut session, &mut events);
    assert!(
        first.passes >= 2,
        "a fresh build with references runs again"
    );
    assert!(
        (events.iter()).any(|event| matches!(event, BuildEvent::PassDone(_))),
        "each pass before the last is shown"
    );
    assert!(
        (first.warnings.iter()).all(|warning| {
            !warning.diagnostic.message.contains("may have changed")
                && !warning.diagnostic.message.contains("undefined")
        }),
        "the last pass settles the references: {:?}",
        first.warnings
    );
    let again = run(&job, &mut session, &mut Vec::new());
    assert_eq!(again.passes, 1, "an unchanged build settles in one pass");
    assert_eq!(hashes(&again.pdf), hashes(&first.pdf));
}

#[test]
fn an_unsaved_edit_builds_like_the_same_text_on_disk() {
    let (unsaved_dir, saved_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let paper = prose(PAPER, 12);
    let edited = paper.replace(
        "\\section{Results}\n",
        "\\section{Results}\nAn unsaved sentence. ",
    );
    std::fs::write(unsaved_dir.path().join("main.tex"), &paper).unwrap();
    std::fs::write(saved_dir.path().join("main.tex"), &edited).unwrap();
    let mut session = None;
    run(
        &job(unsaved_dir.path(), Vec::new(), None),
        &mut session,
        &mut Vec::new(),
    );
    let unsaved = vec![UnsavedText {
        file: unsaved_dir.path().join("main.tex"),
        text: edited,
    }];
    let from_buffer = run(
        &job(unsaved_dir.path(), unsaved, None),
        &mut session,
        &mut Vec::new(),
    );
    let from_disk = run(
        &job(saved_dir.path(), Vec::new(), None),
        &mut None,
        &mut Vec::new(),
    );
    assert_eq!(hashes(&from_buffer.pdf), hashes(&from_disk.pdf));
}

#[test]
fn pages_so_far_arrive_before_the_full_build() {
    let dir = tempfile::tempdir().unwrap();
    let paper = prose(PAPER, 12);
    std::fs::write(dir.path().join("main.tex"), &paper).unwrap();
    let mut session = None;
    run(
        &job(dir.path(), Vec::new(), None),
        &mut session,
        &mut Vec::new(),
    );
    let edited = paper.replacen("The quick", "An early edit. The quick", 1);
    std::fs::write(dir.path().join("main.tex"), &edited).unwrap();
    let mut events = Vec::new();
    let full = run(
        &job(dir.path(), Vec::new(), Some(PageCount(1))),
        &mut session,
        &mut events,
    );
    let so_far = (events.iter()).find_map(|event| match event {
        BuildEvent::PagesSoFar(output) => Some(output),
        BuildEvent::PassDone(_) => None,
    });
    let so_far = so_far.expect("an edit on page 1 shows page 1 before the full build");
    assert_eq!(hashes(&so_far.pdf)[..1], hashes(&full.pdf)[..1]);
    assert!(
        hashes(&so_far.pdf).len() < hashes(&full.pdf).len(),
        "the pages so far stop soon after the visible page"
    );
}

pub const SYNCED: &str = r"\documentclass{article}
\begin{document}
Quokka opens the first page.
\newpage
A filler paragraph.

Narwhal sits on the second page.
\input{part}
\end{document}
";

#[test]
fn synctex_joins_source_lines_to_the_glyphs_they_drew() {
    for engine in Engine::ALL {
        let dir = tempfile::tempdir().unwrap();
        let (main, part) = (dir.path().join("main.tex"), dir.path().join("part.tex"));
        std::fs::write(&main, SYNCED).unwrap();
        std::fs::write(&part, "Text before.\n\nAxolotl comes from a part.\n").unwrap();
        let unsaved = vec![UnsavedText {
            file: part.clone(),
            text: "Unsaved text before.\n\nAxolotl comes from a part.\n".into(),
        }];
        let output = run(
            &Job {
                default: engine,
                ..job(dir.path(), unsaved, None)
            },
            &mut None,
            &mut Vec::new(),
        );
        let document = Arc::new(Document::open(Arc::from(output.pdf)).unwrap());
        for (word, file, line, page) in [
            ("Quokka", &main, 3, 0),
            ("Narwhal", &main, 7, 1),
            ("Axolotl", &part, 3, 1),
        ] {
            let text = document.read_text(page).unwrap();
            let byte = text
                .text
                .find(word)
                .unwrap_or_else(|| panic!("{word} is on page {page}"));
            let chars = text.chars_in(byte..byte + 1);
            let quad = text.chars[chars.start].quad;
            let x = quad.iter().map(|corner| corner.x).sum::<f32>() / 4.0;
            let y = quad.iter().map(|corner| corner.y).sum::<f32>() / 4.0;
            assert_eq!(
                output.synctex.source(PageIndex(page), Point::new(x, y)),
                Some(Jump::Source {
                    file: SourceFile::Project(file.clone()),
                    at: LineColumn {
                        line: line - 1,
                        column: 0,
                    },
                }),
                "{engine:?}: a click on {word} leads to its line"
            );
            let place = output.synctex.place(file, line - 1).unwrap();
            assert_eq!(
                place.at.page,
                PageIndex(page),
                "{engine:?}: {word}'s line is on its page"
            );
            assert!(
                (place.at.at.y - y).abs() < 4.0,
                "{engine:?}: {word}'s line is placed at {} on a page where it shows at {y}",
                place.at.at.y
            );
        }
    }
}
