use std::path::Path;
use std::sync::Arc;

use model::latex::fork::PageCount;
use model::latex::{Engine, Main};
use model::typeset::PageHash;
use reader::pdf::Document;
use typeset::latex::build::{self, BuildEvent, EngineSession, Job, Outcome, Output, UnsavedText};
use typeset::latex::fork::Still;

use crate::fork::{PAPER, prose};
use crate::tex;

pub const FORWARD: &str = "See Section~\\ref{sec:last} first. ";

pub fn job(root: &Path, unsaved: Vec<UnsavedText>, visible: Option<PageCount>) -> Job {
    Job {
        main: Main::of(root.join("main.tex")).unwrap(),
        default: Engine::PdfTex,
        out: root.join("out"),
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
            !warning.message.contains("may have changed") && !warning.message.contains("undefined")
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
