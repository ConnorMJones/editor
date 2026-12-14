use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use model::latex::fork::{
    DEFAULT_EVERY_MS, LineMark, PAGES_SO_FAR, PageCount, Resume, UnsavedCopy, UnsavedFiles,
};
use model::latex::synctex::{self, SyncTex};
use model::latex::{Engine, MAGIC_LINES, Magic, Main, Program, Wanted, magic};
use model::typeset::{Diagnostic, LineColumn, Origin, SourceFile, Warning};

use crate::latex::fork::{
    self, AuxFiles, BuildFolder, Checkpoints, End, ForkError, Session, Start, Still, TERMINAL,
};
use crate::latex::hooks::{self, Report};
use crate::latex::programs::Programs;
use crate::latex::tree::Tree;

pub const MAX_PASSES: u8 = 5;
pub const UNWRITABLE: &str = "I can't write on file `";
pub const BIBTEX_ERROR: i32 = 2;
pub const UNSAVED: &str = "edt-unsaved";

pub struct Job {
    pub main: Main,
    pub default: Engine,
    pub out: BuildFolder,
    pub unsaved: Vec<UnsavedText>,
    pub cursor: Option<LineMark>,
    pub visible: Option<PageCount>,
}

pub struct UnsavedText {
    pub file: PathBuf,
    pub text: String,
}

pub struct EngineSession {
    pub session: Session,
    pub engine: Engine,
}

pub enum Outcome {
    Built(Output),
    Failed(Report),
    Missing(Vec<Wanted>),
    Superseded,
}

pub enum BuildEvent {
    PagesSoFar(Output),
    PassDone(Output),
}

pub struct Output {
    pub engine: Engine,
    pub pdf: Vec<u8>,
    pub errors: Vec<Diagnostic>,
    pub warnings: Vec<Warning>,
    pub reads: Vec<PathBuf>,
    pub synctex: SyncTex,
    pub passes: u8,
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("reading {}: {reason}", .path.display())]
    Read {
        path: PathBuf,
        reason: std::io::Error,
    },
    #[error("starting {program}: {reason}")]
    Start {
        program: &'static str,
        reason: std::io::Error,
    },
    #[error("{} is not inside the project", .file.display())]
    NotInProject { file: PathBuf },
    #[error(transparent)]
    Fork(#[from] ForkError),
}

#[derive(Clone, Copy, Debug)]
enum Rerun {
    Folders,
    Bibliography,
    References,
}

struct Collected {
    terminal: String,
    report: Report,
    pdf: Option<Vec<u8>>,
    reads: Vec<PathBuf>,
    synctex: SyncTex,
}

pub fn build(
    tree: &Tree,
    programs: &Programs,
    library: &Path,
    engine_session: &mut Option<EngineSession>,
    job: &Job,
    still: &mut dyn FnMut() -> Still,
    event: &mut dyn FnMut(BuildEvent),
) -> Result<Outcome, BuildError> {
    let _span = tracing::info_span!("latex build", main = %job.main.file().display()).entered();
    let read = |path: &Path| {
        std::fs::read(path).map_err(|reason| BuildError::Read {
            path: path.to_owned(),
            reason,
        })
    };
    let main_text = match job
        .unsaved
        .iter()
        .find(|unsaved| unsaved.file == job.main.file())
    {
        Some(unsaved) => Cow::Borrowed(unsaved.text.as_str()),
        None => Cow::Owned(String::from_utf8_lossy(&read(job.main.file())?).into_owned()),
    };
    let mut engine = job.default;
    for (index, line) in main_text.lines().take(MAGIC_LINES).enumerate() {
        match magic(line) {
            Some(Magic::Program(named)) => engine = named,
            Some(Magic::UnknownProgram(name)) => {
                let place = LineColumn {
                    line: index,
                    column: 0,
                };
                return Ok(Outcome::Failed(Report {
                    errors: vec![Diagnostic {
                        origin: Origin::Span {
                            file: SourceFile::Project(job.main.file().to_owned()),
                            start: place,
                            end: place,
                        },
                        message: format!("{name} is not pdflatex, xelatex or lualatex"),
                        hints: Vec::new(),
                    }],
                    warnings: Vec::new(),
                    wanted: Vec::new(),
                }));
            }
            Some(Magic::Root(_)) | None => {}
        }
    }
    let create = |dir: &Path| {
        std::fs::create_dir_all(dir).map_err(|reason| BuildError::Read {
            path: dir.to_owned(),
            reason,
        })
    };
    let copies = job.out.join(UNSAVED);
    let mut unsaved = Vec::with_capacity(job.unsaved.len());
    for text in &job.unsaved {
        let inside =
            (text.file.strip_prefix(job.main.root())).map_err(|_| BuildError::NotInProject {
                file: text.file.clone(),
            })?;
        let copy = copies.join(inside);
        create(copy.parent().unwrap_or(&copies))?;
        fork::replace(&copy, text.text.as_bytes())?;
        unsaved.push(UnsavedCopy {
            original: text.file.clone(),
            copy,
        });
    }
    let resume = Resume {
        line: job.cursor.clone(),
        unsaved: UnsavedFiles(unsaved),
        stop_after: job.visible,
    };
    let stem = job.main.job();
    let aux = job.out.join(format!("{stem}.aux"));
    let cited = job.out.join(format!("{stem}.edt-cited"));
    let mut passes = 0;
    loop {
        let _pass = tracing::info_span!("latex pass", pass = passes + 1).entered();
        create(&job.out)?;
        let before = AuxFiles::take(&job.out)?;
        let mut pages_so_far = |pages: PageCount| {
            let _span = tracing::info_span!("latex pages so far", pages = pages.0).entered();
            let collected = collect(tree, programs, job, engine, &job.out.join(PAGES_SO_FAR));
            match collected {
                Ok(Collected {
                    report,
                    pdf: Some(pdf),
                    reads,
                    synctex,
                    ..
                }) => event(BuildEvent::PagesSoFar(Output {
                    engine,
                    pdf,
                    errors: report.errors,
                    warnings: report.warnings,
                    reads,
                    synctex,
                    passes,
                })),
                Ok(Collected { pdf: None, .. }) => {
                    tracing::warn!(pages = pages.0, "the pages so far have no PDF")
                }
                Err(error) => tracing::warn!(%error, "reading the pages so far"),
            }
        };
        let resumed = match engine_session {
            Some(EngineSession {
                session,
                engine: running,
            }) if *running == engine => {
                match session.edit(resume.clone(), still, &mut pages_so_far) {
                    Ok(ran) => Some(ran),
                    Err(ForkError::NoCheckpoint) => None,
                    Err(error) => return Err(error.into()),
                }
            }
            Some(_) | None => None,
        };
        let ran = match resumed {
            Some(ran) => ran,
            None => {
                *engine_session = None;
                let (session, ran) = Session::start(
                    Start {
                        tree,
                        programs,
                        library,
                        main: &job.main,
                        out: &job.out,
                        engine,
                        every: Duration::from_millis(DEFAULT_EVERY_MS),
                        resume: resume.clone(),
                        checkpoints: Checkpoints::On,
                    },
                    still,
                    &mut pages_so_far,
                )?;
                *engine_session = Some(EngineSession { session, engine });
                ran
            }
        };
        tracing::info!(from = ?ran.from, took = ?ran.took, end = ?ran.end, "latex run");
        match ran.end {
            End::Superseded => return Ok(Outcome::Superseded),
            End::Finished => {}
        }
        passes += 1;
        let Collected {
            terminal,
            mut report,
            pdf,
            reads,
            synctex,
        } = collect(tree, programs, job, engine, &job.out)?;
        match report.wanted.as_slice() {
            [] => {}
            [_, ..] => {
                *engine_session = None;
                return Ok(Outcome::Missing(report.wanted));
            }
        }
        let unwritable: Vec<PathBuf> = (terminal.lines())
            .filter_map(|line| line.split_once(UNWRITABLE).map(|(_, rest)| rest))
            .filter_map(|rest| rest.split_once('\'').map(|(file, _)| file))
            .filter_map(|file| Path::new(file).parent().map(|dir| job.out.join(dir)))
            .collect();
        for dir in &unwritable {
            create(dir)?;
        }
        let aux_text = std::fs::read_to_string(&aux).unwrap_or_default();
        let bibliographies: Vec<PathBuf> = (aux_text.lines())
            .filter_map(|line| line.strip_prefix("\\bibdata{")?.strip_suffix('}'))
            .flat_map(|names| names.split(','))
            .map(|name| (job.main.root()).join(format!("{}.bib", name.trim_end_matches(".bib"))))
            .filter(|file| file.is_file())
            .collect();
        let mut citations: String = (aux_text.lines())
            .filter(|line| {
                line.starts_with("\\citation")
                    || line.starts_with("\\bibdata")
                    || line.starts_with("\\bibstyle")
            })
            .flat_map(|line| [line, "\n"])
            .collect();
        for file in &bibliographies {
            let stamp = std::fs::metadata(file)
                .and_then(|meta| meta.modified())
                .ok();
            citations.push_str(&format!("{} {stamp:?}\n", file.display()));
        }
        let bibtex = match bibliographies.as_slice() {
            [] => None,
            [_, ..] => (std::fs::read_to_string(&cited).ok().as_deref()
                != Some(citations.as_str()))
            .then_some(Rerun::Bibliography),
        };
        match bibtex {
            Some(_) => {
                let _bibtex = tracing::info_span!("latex bibtex").entered();
                let mut bib_inputs = job.main.root().to_owned().into_os_string();
                bib_inputs.push(":");
                let ran = Command::new(programs.path(Program::BibTex))
                    .envs(tree.env())
                    .env("PATH", programs.dir())
                    .env("TEXMFOUTPUT", &job.out)
                    .env("BIBINPUTS", &bib_inputs)
                    .current_dir(&job.out)
                    .arg(stem.as_str())
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .map_err(|reason| BuildError::Start {
                        program: Program::BibTex.file(),
                        reason,
                    })?;
                match ran.status.code() {
                    Some(code) if code < BIBTEX_ERROR => {}
                    Some(_) | None => report.errors.push(Diagnostic {
                        origin: Origin::Detached,
                        message: format!(
                            "bibtex failed: {}",
                            String::from_utf8_lossy(&ran.stdout).trim()
                        ),
                        hints: Vec::new(),
                    }),
                }
                std::fs::write(&cited, &citations).map_err(|reason| BuildError::Read {
                    path: cited.clone(),
                    reason,
                })?;
            }
            None => {}
        }
        let references = (AuxFiles::take(&job.out)? != before).then_some(Rerun::References);
        let rerun = match unwritable.as_slice() {
            [_, ..] => {
                *engine_session = None;
                Some(Rerun::Folders)
            }
            [] => bibtex.or(references),
        };
        match (pdf, rerun.filter(|_| passes < MAX_PASSES)) {
            (Some(pdf), rerun) => {
                let output = Output {
                    engine,
                    pdf,
                    errors: report.errors,
                    warnings: report.warnings,
                    reads: reads.into_iter().chain(bibliographies).collect(),
                    synctex,
                    passes,
                };
                match rerun {
                    Some(why) => {
                        tracing::info!(?why, "latex rerun");
                        event(BuildEvent::PassDone(output));
                        match still() {
                            Still::Wanted => {}
                            Still::Superseded => return Ok(Outcome::Superseded),
                        }
                    }
                    None => return Ok(Outcome::Built(output)),
                }
            }
            (None, Some(why)) => tracing::info!(?why, "latex rerun without a PDF"),
            (None, None) => return Ok(Outcome::Failed(report)),
        }
    }
}

fn collect(
    tree: &Tree,
    programs: &Programs,
    job: &Job,
    engine: Engine,
    dir: &Path,
) -> Result<Collected, BuildError> {
    let read = |path: &Path| {
        std::fs::read(path).map_err(|reason| BuildError::Read {
            path: path.to_owned(),
            reason,
        })
    };
    let stem = job.main.job();
    let terminal = String::from_utf8_lossy(&read(&dir.join(TERMINAL))?).into_owned();
    let report = hooks::read(&terminal, job.main.root(), &tree.root);
    let pdf_file = dir.join(format!("{stem}.pdf"));
    match engine {
        Engine::XeTex => {
            let xdv = dir.join(format!("{stem}.xdv"));
            match std::fs::metadata(&xdv) {
                Ok(_) => {
                    let _span = tracing::info_span!("latex xdvipdfmx").entered();
                    let status = Command::new(programs.path(Program::XdviPdfmx))
                        .envs(tree.env())
                        .args(["-q", "-E", "-o"])
                        .arg(&pdf_file)
                        .arg(&xdv)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .map_err(|reason| BuildError::Start {
                            program: Program::XdviPdfmx.file(),
                            reason,
                        })?;
                    match status.code() {
                        Some(0) => {}
                        Some(_) | None => tracing::warn!(%status, "xdvipdfmx failed"),
                    }
                }
                Err(_) => {}
            }
        }
        Engine::PdfTex | Engine::LuaTex => {}
    }
    let pdf = std::fs::read(&pdf_file).ok();
    let fls = std::fs::read_to_string(dir.join(format!("{stem}.fls"))).unwrap_or_default();
    let mut reads: Vec<PathBuf> = (fls.lines())
        .filter_map(|line| line.strip_prefix("INPUT "))
        .map(|file| match Path::new(file).is_absolute() {
            true => PathBuf::from(file),
            false => job.main.root().join(file),
        })
        .filter(|file| file.starts_with(job.main.root()) && !file.starts_with(&job.out))
        .collect();
    reads.sort_unstable();
    reads.dedup();
    let copies = job.out.join(UNSAVED);
    // An unsaved buffer is read from its copy, which stands for the file it copies.
    let classify = |path: &Path| match path.strip_prefix(&copies) {
        Ok(inside) => SourceFile::Project(job.main.root().join(inside)),
        Err(_) => hooks::source_file(path, job.main.root(), &tree.root),
    };
    let synctex = std::fs::read_to_string(dir.join(format!("{stem}.synctex")))
        .map(|text| synctex::parse(&text, classify))
        .unwrap_or_default();
    Ok(Collected {
        terminal,
        report,
        pdf,
        reads,
        synctex,
    })
}
