use std::cmp::Ordering;
use std::ops::Range;
use std::time::Duration;

use model::latex::Engine;
use model::latex::fork::{Digest, PAGES_SO_FAR, PageCount, Resume, UnsavedCopy, UnsavedFiles};
use typeset::latex::fork::{AuxFiles, Checkpoints, End, ForkError, Still};

use crate::fork::{Outputs, PAPER, Project, document, pages, prose};
use crate::tex;

pub const CASES_ENV: &str = "EDT_FUZZ_CASES";
pub const SEED_ENV: &str = "EDT_FUZZ_SEED";
pub const DEFAULT_CASES: usize = 4;
pub const DEFAULT_SEED: u64 = 0x5eed_7e70;
pub const BEGIN_DOCUMENT: &str = "\\begin{document}";

pub const BOOK: &str = r"\documentclass[11pt]{report}
\usepackage{amsmath}
\usepackage{tikz}
\usepackage[numbers]{natbib}
\usepackage{hyperref}
\begin{document}
\tableofcontents
\chapter{Opening}\label{ch:open}
PROSE See Chapter~\ref{ch:middle} and \citet{knuth}.

\begin{itemize}
\item First point.
\item Second point.
\end{itemize}
PROSE
\section{Details}
\begin{equation}\label{eq:one} e^{i\pi} + 1 = 0 \end{equation}
PROSE Equation~\eqref{eq:one} \citep{lamport}.
\chapter{Middle}\label{ch:middle}
PROSE
\begin{enumerate}
\item One.
\item Two.
\end{enumerate}
\begin{figure}[h]\centering
\begin{tikzpicture}\draw (0,0) circle (1); \draw (0,0) -- (1,1);\end{tikzpicture}
\caption{A circle.}\label{fig:circle}\end{figure}
PROSE Figure~\ref{fig:circle}.

PROSE
\chapter{Closing}
PROSE

PROSE
\begin{thebibliography}{9}
\bibitem[Knuth(1984)]{knuth} D. Knuth. The TeXbook. 1984.
\bibitem[Lamport(1994)]{lamport} L. Lamport. LaTeX. 1994.
\end{thebibliography}
\end{document}
";

pub const SPLIT_MAIN: &str = r"\documentclass[11pt]{article}
\usepackage{amsmath}
\usepackage{hyperref}
\begin{document}
\section{Main}\label{sec:main}
PROSE See Section~\ref{sec:chapter}.

\input{chapter}
\section{After}
PROSE
\end{document}
";

pub const SPLIT_CHAPTER: &str = r"\section{Chapter}\label{sec:chapter}
PROSE

PROSE Back to Section~\ref{sec:main}.
";

#[derive(Clone, Copy, Debug)]
pub enum Corpus {
    Paper,
    Book,
    Chapters,
}

pub const CORPUS: [Corpus; 3] = [Corpus::Paper, Corpus::Book, Corpus::Chapters];

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    InsertWord,
    DeleteWord,
    ReplaceWord,
    SplitParagraph,
    JoinParagraphs,
    AddSection,
    AddLabel,
    Preamble,
}

pub const KINDS: [Kind; 8] = [
    Kind::InsertWord,
    Kind::DeleteWord,
    Kind::ReplaceWord,
    Kind::SplitParagraph,
    Kind::JoinParagraphs,
    Kind::AddSection,
    Kind::AddLabel,
    Kind::Preamble,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    Preamble,
    Begin,
    Blank,
    Prose,
    Other,
}

pub struct Edit {
    pub kind: Kind,
    pub file: usize,
    pub range: Range<usize>,
    pub with: String,
}

pub struct Rng(u64);

pub type Files = Vec<(&'static str, String)>;

impl Corpus {
    pub fn files(self) -> Files {
        match self {
            Corpus::Paper => vec![("main.tex", prose(PAPER, 12))],
            Corpus::Book => vec![("main.tex", prose(BOOK, 10))],
            Corpus::Chapters => vec![
                ("main.tex", prose(SPLIT_MAIN, 8)),
                ("chapter.tex", prose(SPLIT_CHAPTER, 8)),
            ],
        }
    }
}

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

impl Edit {
    pub fn random(rng: &mut Rng, files: &Files) -> Edit {
        loop {
            let kind = KINDS[rng.below(KINDS.len())];
            let places = {
                let mut places = Vec::new();
                for (file, (name, text)) in files.iter().enumerate() {
                    let body = match *name {
                        "main.tex" => text.find(BEGIN_DOCUMENT).unwrap(),
                        _ => 0,
                    };
                    let mut start = 0;
                    let mut seen = [Line::Other, Line::Other];
                    for line in text.split_inclusive('\n') {
                        let this = match (line, start.cmp(&body)) {
                            (line, _) if line.starts_with(BEGIN_DOCUMENT) => Line::Begin,
                            (_, Ordering::Less) => Line::Preamble,
                            ("\n", _) => Line::Blank,
                            (line, _) if line.starts_with(|c: char| c.is_ascii_alphabetic()) => {
                                Line::Prose
                            }
                            (_, Ordering::Equal | Ordering::Greater) => Line::Other,
                        };
                        let spaces = line.match_indices(' ').map(|(at, _)| start + at);
                        match (kind, this, seen) {
                            (Kind::InsertWord | Kind::AddLabel, Line::Prose, _) => {
                                places.extend(spaces.map(|at| (file, at + 1..at + 1)));
                            }
                            (Kind::SplitParagraph, Line::Prose, _) => {
                                places.extend(spaces.map(|at| (file, at..at + 1)));
                            }
                            (Kind::DeleteWord, Line::Prose, _) => {
                                places.extend(
                                    words(text, start, spaces)
                                        .into_iter()
                                        .map(|word| (file, word.start..word.end + 1)),
                                );
                            }
                            (Kind::ReplaceWord, Line::Prose, _) => {
                                places.extend(
                                    words(text, start, spaces)
                                        .into_iter()
                                        .map(|word| (file, word)),
                                );
                            }
                            (Kind::AddSection, Line::Prose, _) => places.push((file, start..start)),
                            (Kind::JoinParagraphs, Line::Prose, [Line::Prose, Line::Blank]) => {
                                places.push((file, start - 1..start));
                            }
                            (Kind::Preamble, Line::Begin, _) => places.push((file, start..start)),
                            (
                                Kind::InsertWord
                                | Kind::DeleteWord
                                | Kind::ReplaceWord
                                | Kind::SplitParagraph
                                | Kind::JoinParagraphs
                                | Kind::AddSection
                                | Kind::AddLabel
                                | Kind::Preamble,
                                Line::Begin
                                | Line::Preamble
                                | Line::Blank
                                | Line::Prose
                                | Line::Other,
                                _,
                            ) => {}
                        }
                        seen = [seen[1], this];
                        start += line.len();
                    }
                }
                places
            };
            match places.len() {
                0 => continue,
                count => {
                    let (file, range) = places[rng.below(count)].clone();
                    let name: String = (rng.next().to_string().bytes())
                        .map(|digit| char::from(b'a' + (digit - b'0')))
                        .collect();
                    let with = match kind {
                        Kind::InsertWord => "inserted ".to_owned(),
                        Kind::DeleteWord | Kind::JoinParagraphs => String::new(),
                        Kind::ReplaceWord => "changed".to_owned(),
                        Kind::SplitParagraph => "\n\n".to_owned(),
                        Kind::AddSection => format!("\\section{{Added {name}}}\n"),
                        Kind::AddLabel => {
                            format!("\\label{{fuzz:{name}}}See~\\ref{{fuzz:{name}}}. ")
                        }
                        Kind::Preamble => format!("\\newcommand{{\\fuzz{name}}}{{x}}\n"),
                    };
                    return Edit {
                        kind,
                        file,
                        range,
                        with,
                    };
                }
            }
        }
    }
}

pub fn words(text: &str, start: usize, spaces: impl Iterator<Item = usize>) -> Vec<Range<usize>> {
    let ends: Vec<usize> = spaces.collect();
    let starts = std::iter::once(start).chain(ends.iter().map(|end| end + 1));
    (starts.zip(ends.clone()))
        .map(|(from, end)| from..end)
        .filter(|word| {
            !word.is_empty()
                && text[word.clone()]
                    .bytes()
                    .all(|byte| byte.is_ascii_alphabetic())
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub enum Delivery {
    Disk,
    Unsaved,
}

#[derive(Clone, Copy, Debug)]
pub enum Interrupt {
    Never,
    After(u32),
}

pub fn fuzz(engine: Engine) {
    let tex = tex();
    let cases = match std::env::var(CASES_ENV) {
        Ok(cases) => cases.parse().expect("EDT_FUZZ_CASES is a count"),
        Err(_) => DEFAULT_CASES,
    };
    let seed = match std::env::var(SEED_ENV) {
        Ok(seed) => seed.parse().expect("EDT_FUZZ_SEED is a number"),
        Err(_) => DEFAULT_SEED,
    };
    let mut failures: Vec<String> = Vec::new();
    for corpus in CORPUS {
        let mixed = Digest::of(format!("{}-{corpus:?}", engine.format()).as_bytes());
        let mut rng = Rng::new(seed ^ mixed.0);
        let mut files = corpus.files();
        let mut saved: Vec<String> = files.iter().map(|(_, text)| text.clone()).collect();
        let project = Project::new(&files, engine);
        let copies = project.dir.path().join("unsaved");
        std::fs::create_dir_all(&copies).unwrap();
        project.warm(tex);
        let mut last_pages = pages(tex, engine, &project.out.join(document(engine))).len();
        let mut live = project.session(tex, Checkpoints::On, Resume::default());
        let mut took: Vec<Duration> = Vec::with_capacity(cases);
        let (mut cold, mut superseded, mut partial) = (0, 0, 0);
        for step in 0..cases {
            let mut interrupt = match rng.below(5) {
                0 => Interrupt::After(rng.below(6) as u32),
                _ => Interrupt::Never,
            };
            let carried = AuxFiles::take(&project.out).unwrap();
            let (edit, delivery, resume, so_far) = loop {
                let edit = Edit::random(&mut rng, &files);
                let delivery = match rng.below(3) {
                    0 => Delivery::Unsaved,
                    _ => Delivery::Disk,
                };
                let (name, text) = &mut files[edit.file];
                text.replace_range(edit.range.clone(), &edit.with);
                match delivery {
                    Delivery::Disk => {
                        std::fs::write(project.root.join(&name), &text).unwrap();
                        saved[edit.file] = text.clone();
                    }
                    Delivery::Unsaved => std::fs::write(copies.join(&name), &text).unwrap(),
                }
                let unsaved = (files.iter().zip(&saved))
                    .filter(|((_, text), saved)| text != *saved)
                    .map(|((name, _), _)| UnsavedCopy {
                        original: project.root.join(name),
                        copy: copies.join(name),
                    })
                    .collect();
                let stop_after = match rng.below(2) {
                    0 => Some(PageCount(1 + rng.below(last_pages.max(1)) as u32)),
                    _ => None,
                };
                let resume = Resume {
                    line: None,
                    unsaved: UnsavedFiles(unsaved),
                    stop_after,
                };
                let mut polls = 0;
                let mut still = || {
                    polls += 1;
                    match interrupt {
                        Interrupt::After(limit) if polls > limit => Still::Superseded,
                        Interrupt::After(_) | Interrupt::Never => Still::Wanted,
                    }
                };
                let mut so_far = None;
                let end = match live.edit(resume.clone(), &mut still, &mut |pages| {
                    so_far = Some(pages)
                }) {
                    Ok(ran) => {
                        took.push(ran.took);
                        ran.end
                    }
                    Err(ForkError::NoCheckpoint) => {
                        cold += 1;
                        live = project.session(tex, Checkpoints::On, resume.clone());
                        End::Finished
                    }
                    Err(error) => panic!("{corpus:?} step {step}: {error}"),
                };
                match end {
                    End::Finished => break (edit, delivery, resume, so_far),
                    End::Superseded => {
                        superseded += 1;
                        interrupt = Interrupt::Never;
                    }
                }
            };
            let resumed = Outputs::read(&project.out, engine);
            for (name, text) in &files {
                std::fs::write(project.root.join(name), text).unwrap();
            }
            let (fresh, hashes) = project.fresh(tex, &carried);
            for ((name, _), text) in files.iter().zip(&saved) {
                std::fs::write(project.root.join(name), text).unwrap();
            }
            last_pages = hashes.len();
            let case = format!("{}-{corpus:?}-{step}", engine.format());
            let described = format!(
                "{:?} in {} at {:?}, {delivery:?}, stop after {:?} (seed {seed})",
                edit.kind, files[edit.file].0, edit.range, resume.stop_after
            );
            match resumed.differing(&fresh) {
                Ok(()) => {}
                Err(differing) => {
                    let kept = project.keep(&case, &resumed, &fresh);
                    failures.push(format!(
                        "{case}: {differing:?} differ after {described}; kept in {}",
                        kept.display()
                    ));
                }
            }
            match so_far {
                Some(PageCount(count)) => {
                    partial += 1;
                    let file = project.out.join(PAGES_SO_FAR).join(document(engine));
                    let early = pages(tex, engine, &file);
                    let count = count as usize;
                    match (early.get(..count), hashes.get(..count)) {
                        (Some(early), Some(full)) if early == full => {}
                        (early, full) => failures.push(format!(
                            "{case}: the first {count} pages so far differ after {described}: {} early pages, {} full",
                            early.map_or(0, <[_]>::len),
                            full.map_or(0, <[_]>::len)
                        )),
                    }
                }
                None => {}
            }
        }
        took.sort();
        let counts = format!("{cold} cold, {superseded} superseded, {partial} partial");
        match took.as_slice() {
            [] => eprintln!("{} {corpus:?}: no resumes, {counts}", engine.format()),
            resumed => eprintln!(
                "{} {corpus:?}: {} resumes, median {:?}, p95 {:?}, {counts}",
                engine.format(),
                resumed.len(),
                resumed[resumed.len() / 2],
                resumed[(resumed.len() * 95 / 100).min(resumed.len() - 1)],
            ),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn pdftex_resumes_match_fresh_runs() {
    fuzz(Engine::PdfTex);
}

#[test]
fn luatex_resumes_match_fresh_runs() {
    fuzz(Engine::LuaTex);
}

#[test]
fn xetex_resumes_match_fresh_runs() {
    fuzz(Engine::XeTex);
}
