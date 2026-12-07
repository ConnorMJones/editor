use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use helix_core::Rope;
use model::latex::{DEFAULT_MIRROR, Engine, Main, Mirror};
use state::render::latex::{
    self, BuildRequest, Done, LatexRuntime, Request, Settings, Step, UnsavedBuffer,
};
use typeset::latex::fork::{BuildFolder, LIBRARY_ENV, TexforkLibrary};
use typeset::latex::programs::Source;

pub const TREE_ENV: &str = "EDT_TEX_TREE";
pub const PAPER: &str = "\\documentclass{article}\n\\begin{document}\n\\section{One}\nSee Section~\\ref{sec:two}. Some text.\n\\newpage\n\\section{Two}\\label{sec:two}\nMore text.\n\\end{document}\n";

pub fn runtime(builds: &Path) -> LatexRuntime {
    let tree_dir = match std::env::var_os(TREE_ENV) {
        Some(tree) => PathBuf::from(tree),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tex-tree"),
    };
    let library = std::env::var_os(LIBRARY_ENV)
        .unwrap_or_else(|| panic!("the tex tests need {LIBRARY_ENV} set"));
    LatexRuntime::new(Settings {
        tree_dir,
        builds: BuildFolder::new(builds.to_owned()).unwrap(),
        mirror: Mirror::try_from(DEFAULT_MIRROR.to_owned()).unwrap(),
        default: Engine::PdfTex,
        source: Source::from_env().expect("the engines exist"),
        library: TexforkLibrary {
            path: PathBuf::from(library),
        },
    })
}

pub fn project(dir: &Path, text: &str) -> Main {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("main.tex"), text).unwrap();
    let root = dir.canonicalize().unwrap();
    Main::of(root.join("main.tex")).unwrap()
}

pub fn request(main: &Main, generation: u64, unsaved: Vec<UnsavedBuffer>) -> BuildRequest {
    BuildRequest {
        main: main.clone(),
        generation,
        newest: Arc::new(AtomicU64::new(generation)),
        unsaved,
        cursor: None,
        visible: None,
    }
}

pub fn steps(runtime: &LatexRuntime, build: BuildRequest) -> Vec<Step> {
    let done = Mutex::new(Vec::new());
    latex::run(runtime, Request::Build(build), &|step| {
        done.lock().unwrap().push(step);
        true
    });
    (done.into_inner().unwrap().into_iter())
        .filter_map(|done| match done {
            Done::Built { step, .. } => Some(step),
            Done::Progress(_) | Done::Installed | Done::InstallFailed(_) => None,
        })
        .collect()
}

pub fn engines_in(dir: &Path) -> usize {
    let dir = dir.to_string_lossy().into_owned();
    (std::fs::read_dir("/proc").unwrap().flatten())
        .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
        .filter(|cmdline| String::from_utf8_lossy(cmdline).contains(&dir))
        .count()
}

#[test]
fn a_build_streams_its_passes_and_the_next_edit_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime(&dir.path().join("builds"));
    let main = project(&dir.path().join("p"), PAPER);
    let first = steps(&runtime, request(&main, 1, Vec::new()));
    assert!(
        matches!(first.as_slice(), [.., Step::PassDone(_), Step::Complete(_)]),
        "a forward reference shows one pass, then the settled build"
    );
    let unsaved = vec![UnsavedBuffer {
        file: main.file().to_owned(),
        text: Rope::from(PAPER.replace("Some text.", "Some edited text.")),
    }];
    let second = steps(&runtime, request(&main, 2, unsaved));
    assert!(matches!(second.as_slice(), [Step::Complete(_)]));
    let stopped = request(&main, 3, Vec::new());
    stopped
        .newest
        .store(4, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(
        steps(&runtime, stopped).as_slice(),
        [Step::Superseded]
    ));
    latex::run(&runtime, Request::Forget(main), &|_| true);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        engines_in(&dir.path().join("builds")),
        0,
        "forgetting ends every engine"
    );
}

#[test]
fn two_projects_build_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime(&dir.path().join("builds"));
    let mains = [
        project(&dir.path().join("a"), PAPER),
        project(&dir.path().join("b"), PAPER),
    ];
    let built = std::thread::scope(|scope| {
        let runs = mains
            .each_ref()
            .map(|main| scope.spawn(|| steps(&runtime, request(main, 1, Vec::new()))));
        runs.map(|run| run.join().unwrap())
    });
    for steps in &built {
        assert!(matches!(steps.as_slice(), [.., Step::Complete(_)]));
    }
}
