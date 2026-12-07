mod builds;
mod fork;
mod fuzz;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use model::latex::{DEFAULT_MIRROR, Engine, Main, Mirror};
use typeset::latex::build::{self, Job, Outcome};
use typeset::latex::fork::{BuildFolder, Still};
use typeset::latex::programs::{Programs, Source};
use typeset::latex::tree::Tree;

pub const TREE_ENV: &str = "EDT_TEX_TREE";
pub const LIBRARY_ENV: &str = "EDT_TEXFORK";
pub const ENGINES: [Engine; 3] = [Engine::PdfTex, Engine::LuaTex, Engine::XeTex];
pub const INSTALL_ROUNDS: usize = 16;

pub struct Tex {
    pub tree: Tree,
    pub programs: Programs,
    pub library: PathBuf,
}

static TEX: OnceLock<Tex> = OnceLock::new();

pub fn tex() -> &'static Tex {
    TEX.get_or_init(|| {
        let root = match std::env::var_os(TREE_ENV) {
            Some(root) => PathBuf::from(root),
            None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tex-tree"),
        };
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let library = PathBuf::from(
            std::env::var_os(LIBRARY_ENV)
                .unwrap_or_else(|| panic!("the tex tests need {LIBRARY_ENV} set")),
        );
        assert!(
            library.is_file(),
            "{LIBRARY_ENV} names the built libtexfork.so"
        );
        let source = Source::from_env().expect("the engines exist");
        let mirror = Mirror::try_from(DEFAULT_MIRROR.to_owned()).unwrap();
        let mut progress = |step| eprintln!("tex tree: {step:?}");
        let (mut tree, programs) =
            Tree::ready(root, &mirror, &source, &mut progress).expect("the tree installs");
        for (corpus, engine) in fuzz::CORPUS
            .iter()
            .flat_map(|corpus| ENGINES.map(|engine| (*corpus, engine)))
        {
            let dir = tempfile::tempdir().unwrap();
            for (name, text) in corpus.files() {
                std::fs::write(dir.path().join(name), text).unwrap();
            }
            let job = Job {
                main: Main::of(dir.path().join("main.tex")).unwrap(),
                default: engine,
                out: BuildFolder::new(dir.path().join("out")).unwrap(),
                unsaved: Vec::new(),
                cursor: None,
                visible: None,
            };
            let mut rounds = 0;
            loop {
                let mut session = None;
                let built = build::build(
                    &tree,
                    &programs,
                    &library,
                    &mut session,
                    &job,
                    &mut || Still::Wanted,
                    &mut |_| {},
                );
                match built.expect("the build runs") {
                    Outcome::Missing(wanted) => {
                        rounds += 1;
                        assert!(
                            rounds <= INSTALL_ROUNDS,
                            "{corpus:?} keeps missing {wanted:?}"
                        );
                        tree.provide(&wanted, &programs, source.binaries(), &mut progress)
                            .expect("the missing packages install");
                    }
                    Outcome::Built(_) => break,
                    Outcome::Failed(report) => {
                        panic!("{corpus:?} with {engine:?} fails: {:?}", report.errors)
                    }
                    Outcome::Superseded => unreachable!("nothing supersedes a test build"),
                }
            }
        }
        Tex {
            tree,
            programs,
            library,
        }
    })
}
