use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use model::latex::fork::Resume;
use model::latex::{Engine, Main, Program};
use model::typeset::PageHash;
use reader::pdf::Document;
use tempfile::TempDir;
use typeset::latex::fork::{AuxFiles, BuildFolder, Checkpoints, Session, Start, Still, TERMINAL};

use crate::{Tex, tex};

pub const WARM_RUNS: usize = 2;

pub const PAPER: &str = r"\documentclass[11pt]{article}
\usepackage{amsmath,amssymb,amsthm}
\usepackage[margin=2.5cm]{geometry}
\usepackage{graphicx,booktabs}
\usepackage{tikz}
\usepackage[numbers]{natbib}
\usepackage{hyperref}
\newtheorem{theorem}{Theorem}
\title{A Test Paper}\author{Someone}
\begin{document}
\maketitle
\tableofcontents
\section{Introduction}\label{sec:intro}
PROSE As shown in Section~\ref{sec:method}.

PROSE
\section{Method}\label{sec:method}
\begin{theorem}\label{thm:a} For all $n$, $\sum_{k=1}^n k = \frac{n(n+1)}{2}$. \end{theorem}
\begin{align} f(x) &= \int_0^\infty e^{-x t^2}\,dt \\ &= \frac{1}{2}\sqrt{\frac{\pi}{x}} \end{align}
PROSE

PROSE
\begin{figure}[h]\centering
\begin{tikzpicture}\draw[->] (0,0)--(4,0); \draw[->] (0,0)--(0,3); \draw[domain=0:4,smooth,variable=\x] plot ({\x},{0.15*\x*\x});\end{tikzpicture}
\caption{A plot.}\label{fig:plot}\end{figure}
\section{Results}
PROSE Theorem~\ref{thm:a} and Figure~\ref{fig:plot}.

PROSE

PROSE
\section{Conclusion}
PROSE

PROSE
\end{document}
";

pub const SENTENCE: &str = "The quick brown fox jumps over the lazy dog while the paragraph keeps going so that every page holds plenty of ordinary prose for the engine to set. ";

pub fn prose(text: &str, sentences: usize) -> String {
    text.replace("PROSE", &SENTENCE.repeat(sentences))
}

pub struct Outputs {
    pub document: Vec<u8>,
    pub aux: Vec<u8>,
    pub synctex: Vec<u8>,
    pub terminal: Vec<u8>,
}

pub struct Project {
    pub dir: TempDir,
    pub root: PathBuf,
    pub out: BuildFolder,
    pub main: Main,
    pub engine: Engine,
}

impl Outputs {
    pub fn read(out: &Path, engine: Engine) -> Outputs {
        let read = |name: &str| {
            std::fs::read(out.join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
        };
        Outputs {
            document: read(document(engine)),
            aux: read("main.aux"),
            synctex: read("main.synctex"),
            terminal: read(TERMINAL),
        }
    }

    pub fn differing(&self, fresh: &Outputs) -> Result<(), Vec<&'static str>> {
        let differing: Vec<&str> = [
            ("document", self.document == fresh.document),
            ("aux", self.aux == fresh.aux),
            ("synctex", self.synctex == fresh.synctex),
            ("terminal", self.terminal == fresh.terminal),
        ]
        .into_iter()
        .filter_map(|(name, same)| (!same).then_some(name))
        .collect();
        match differing.as_slice() {
            [] => Ok(()),
            [_, ..] => Err(differing),
        }
    }
}

pub fn document(engine: Engine) -> &'static str {
    match engine {
        Engine::XeTex => "main.xdv",
        Engine::PdfTex | Engine::LuaTex => "main.pdf",
    }
}

pub fn pages(tex: &Tex, engine: Engine, file: &Path) -> Vec<PageHash> {
    let pdf = match engine {
        Engine::PdfTex | Engine::LuaTex => std::fs::read(file).unwrap(),
        Engine::XeTex => {
            let pdf = file.with_extension("converted.pdf");
            let status = Command::new(tex.programs.path(Program::XdviPdfmx))
                .envs(tex.tree.env())
                .arg("-q")
                .arg("-o")
                .arg(&pdf)
                .arg(file)
                .status()
                .unwrap();
            assert!(status.success(), "xdvipdfmx converts {}", file.display());
            std::fs::read(&pdf).unwrap()
        }
    };
    Document::open(Arc::from(pdf)).unwrap().page_hashes()
}

impl Project {
    pub fn new(files: &[(&str, String)], engine: Engine) -> Project {
        let dir = tempfile::tempdir().unwrap();
        let (root, out) = (
            dir.path().join("p"),
            BuildFolder::new(dir.path().join("o")).unwrap(),
        );
        std::fs::create_dir_all(&root).unwrap();
        for (name, text) in files {
            std::fs::write(root.join(name), text).unwrap();
        }
        let main = Main::of(root.join("main.tex")).unwrap();
        Project {
            dir,
            root,
            out,
            main,
            engine,
        }
    }

    pub fn session(&self, tex: &Tex, checkpoints: Checkpoints, resume: Resume) -> Session {
        let (session, _) = Session::start(
            Start {
                tree: &tex.tree,
                programs: &tex.programs,
                library: &tex.library,
                main: &self.main,
                out: &self.out,
                engine: self.engine,
                every: Duration::from_millis(0),
                resume,
                checkpoints,
            },
            &mut || Still::Wanted,
            &mut |_| {},
        )
        .expect("the session starts");
        session
    }

    pub fn warm(&self, tex: &Tex) {
        for _ in 0..WARM_RUNS {
            drop(self.session(tex, Checkpoints::Off, Resume::default()));
        }
    }

    pub fn fresh(&self, tex: &Tex, carried: &AuxFiles) -> (Outputs, Vec<PageHash>) {
        let aside = self.dir.path().join("o-live");
        std::fs::rename(&self.out, &aside).unwrap();
        std::fs::create_dir_all(&self.out).unwrap();
        carried.restore(&self.out).unwrap();
        drop(self.session(tex, Checkpoints::Off, Resume::default()));
        let fresh = Outputs::read(&self.out, self.engine);
        let hashes = pages(tex, self.engine, &self.out.join(document(self.engine)));
        std::fs::remove_dir_all(&self.out).unwrap();
        std::fs::rename(&aside, &self.out).unwrap();
        (fresh, hashes)
    }

    pub fn keep(&self, case: &str, resumed: &Outputs, fresh: &Outputs) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tex-failures")
            .join(case);
        std::fs::create_dir_all(&dir).unwrap();
        for (side, outputs) in [("resumed", resumed), ("fresh", fresh)] {
            std::fs::write(dir.join(format!("{side}.document")), &outputs.document).unwrap();
            std::fs::write(dir.join(format!("{side}.aux")), &outputs.aux).unwrap();
            std::fs::write(dir.join(format!("{side}.synctex")), &outputs.synctex).unwrap();
            std::fs::write(dir.join(format!("{side}.terminal")), &outputs.terminal).unwrap();
        }
        for entry in std::fs::read_dir(&self.root).unwrap() {
            let path = entry.unwrap().path();
            std::fs::copy(&path, dir.join(path.file_name().unwrap())).unwrap();
        }
        dir
    }
}

#[test]
fn a_resumed_run_matches_a_fresh_one() {
    let tex = tex();
    let paper = prose(PAPER, 12);
    let project = Project::new(&[("main.tex", paper.clone())], Engine::PdfTex);
    project.warm(tex);
    let mut live = project.session(tex, Checkpoints::On, Resume::default());
    assert!(
        live.checkpoints().count() >= 3,
        "begin-document and pages checkpoint"
    );
    let edited = paper.replace(
        "\\section{Conclusion}\n",
        "\\section{Conclusion}\nAn edited sentence. ",
    );
    std::fs::write(project.root.join("main.tex"), &edited).unwrap();
    let carried = AuxFiles::take(&project.out).unwrap();
    let ran = (live.edit(Resume::default(), &mut || Still::Wanted, &mut |_| {}))
        .expect("a checkpoint is still valid");
    let resumed = Outputs::read(&project.out, project.engine);
    let (fresh, _) = project.fresh(tex, &carried);
    eprintln!("resumed from {:?} in {:?}", ran.from, ran.took);
    match resumed.differing(&fresh) {
        Ok(()) => {}
        Err(differing) => {
            let kept = project.keep("smoke", &resumed, &fresh);
            panic!("{differing:?} differ; kept in {}", kept.display());
        }
    }
}

#[test]
fn a_dropped_session_leaves_no_thread_or_socket_behind() {
    let tex = tex();
    let project = Project::new(&[("main.tex", prose(PAPER, 2))], Engine::PdfTex);
    let threads = |number: u64| {
        let name = format!("texfork-{number}");
        (std::fs::read_dir("/proc/self/task").unwrap().flatten())
            .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
            .filter(|comm| comm.trim_end() == name)
            .count()
    };
    let socket = |number: u64| {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(|dir| PathBuf::from(dir).join("edt"))
            .unwrap_or_else(|| std::env::temp_dir().join("edt"));
        dir.join(format!("texfork-{}-{number}.sock", std::process::id()))
    };
    let session = project.session(tex, Checkpoints::On, Resume::default());
    let number = session.number;
    assert!(threads(number) > 0, "a live session has named threads");
    assert!(socket(number).exists(), "a live session has its socket");
    drop(session);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(threads(number), 0, "the dropped session's threads end");
    assert!(
        !socket(number).exists(),
        "the dropped session's socket is gone"
    );
}
