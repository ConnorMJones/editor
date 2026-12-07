use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub mod fork;
pub mod sources;
pub mod synctex;

pub const DEFAULT_MIRROR: &str = "https://mirror.ctan.org/systems/texlive/tlnet/";
pub const MAGIC_LINES: usize = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
pub enum Engine {
    #[default]
    #[serde(rename = "pdflatex")]
    PdfTex,
    #[serde(rename = "xelatex")]
    XeTex,
    #[serde(rename = "lualatex")]
    LuaTex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Program {
    PdfTex,
    XeTex,
    LuaHbTex,
    BibTex,
    XdviPdfmx,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TexName(Box<str>); // private: a name with a slash, a NUL or no characters can name a file outside the tree.

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Main {
    root: PathBuf, // private: `Main::of` derives these four from the file. Set alone, the root can stop being the file's folder or the job name can stop matching the file.
    file: PathBuf,
    relative: PathBuf,
    job: TexName,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BadMain {
    #[error("{} is not a file in a folder", .file.display())]
    NoFolder { file: PathBuf },
    #[error("the name of {} cannot be a TeX job name", .file.display())]
    JobName { file: PathBuf },
    #[error("{} does not exist", .file.display())]
    Missing { file: PathBuf },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Wanted {
    File(TexName),
    Metric(TexName),
    Mapped(TexName),
    Language(TexName),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Catalogue,
    Fetching { done: u64, total: u64 },
    Unpacking { done: usize, total: usize },
    Indexing,
    Format(Engine),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Magic<'a> {
    Root(&'a str),
    Program(Engine),
    UnknownProgram(&'a str),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum Mirror {
    Http(String),
    Folder(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InstallError {
    #[error("fetching {url}: {reason}")]
    Fetch { url: String, reason: String },
    #[error("{package} does not match the catalogue's checksum")]
    Checksum { package: String },
    #[error("unpacking {package}: {reason}")]
    Unpack { package: String, reason: String },
    #[error("line {line} of the TeX Live catalogue: {reason}")]
    Catalogue { line: usize, reason: String },
    #[error("{}: {reason}", .path.display())]
    Disk { path: PathBuf, reason: String },
    #[error("building the {format} format failed, see {}", .log.display())]
    Format { format: &'static str, log: PathBuf },
    #[error("the mirror holds TeX Live {mirror}, the installed tree is {tree}")]
    Release { mirror: u16, tree: u16 },
    #[error("starting {program}: {reason}")]
    Program {
        program: &'static str,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not an http(s) URL ending in / or an absolute folder")]
pub struct BadMirror(String);

impl Engine {
    pub const ALL: [Engine; 3] = [Engine::PdfTex, Engine::XeTex, Engine::LuaTex];

    pub fn format(self) -> &'static str {
        match self {
            Engine::PdfTex => "pdflatex",
            Engine::XeTex => "xelatex",
            Engine::LuaTex => "lualatex",
        }
    }

    pub fn program(self) -> Program {
        match self {
            Engine::PdfTex => Program::PdfTex,
            Engine::XeTex => Program::XeTex,
            Engine::LuaTex => Program::LuaHbTex,
        }
    }

    pub fn named(format: &str) -> Option<Engine> {
        Engine::ALL
            .into_iter()
            .find(|engine| engine.format() == format)
    }
}

impl Program {
    pub const ALL: [Program; 5] = [
        Program::PdfTex,
        Program::XeTex,
        Program::LuaHbTex,
        Program::BibTex,
        Program::XdviPdfmx,
    ];

    pub fn file(self) -> &'static str {
        match self {
            Program::PdfTex => "pdftex",
            Program::XeTex => "xetex",
            Program::LuaHbTex => "luahbtex",
            Program::BibTex => "bibtex",
            Program::XdviPdfmx => "xdvipdfmx",
        }
    }
}

impl Main {
    pub fn of(file: PathBuf) -> Result<Main, BadMain> {
        let (root, relative) = match (file.parent(), file.file_name()) {
            (Some(root), Some(name)) => (root.to_owned(), PathBuf::from(name)),
            (Some(_) | None, _) => return Err(BadMain::NoFolder { file }),
        };
        let job = (file.file_stem().and_then(|stem| stem.to_str())).and_then(TexName::new);
        match job {
            Some(job) => Ok(Main {
                root,
                file,
                relative,
                job,
            }),
            None => Err(BadMain::JobName { file }),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    pub fn relative(&self) -> &Path {
        &self.relative
    }

    pub fn job(&self) -> &TexName {
        &self.job
    }
}

impl TexName {
    pub fn new(name: &str) -> Option<TexName> {
        match name.is_empty() || name.contains(['/', '\0']) || name == "." || name == ".." {
            true => None,
            false => Some(TexName(name.into())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TexName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Wanted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Wanted::File(name) => write!(f, "the file {name}"),
            Wanted::Metric(name) => write!(f, "the metrics of the font {name}"),
            Wanted::Mapped(name) => write!(f, "an outline for the font {name}"),
            Wanted::Language(name) => write!(f, "the babel language {name}"),
        }
    }
}

impl Default for Mirror {
    fn default() -> Mirror {
        Mirror::Http(DEFAULT_MIRROR.to_owned())
    }
}

impl TryFrom<String> for Mirror {
    type Error = BadMirror;

    fn try_from(text: String) -> Result<Mirror, BadMirror> {
        let http =
            (text.starts_with("https://") || text.starts_with("http://")) && text.ends_with('/');
        match (http, PathBuf::from(&text)) {
            (true, _) => Ok(Mirror::Http(text)),
            (false, path) if path.is_absolute() => Ok(Mirror::Folder(path)),
            (false, _) => Err(BadMirror(text)),
        }
    }
}

pub fn magic(line: &str) -> Option<Magic<'_>> {
    let rest = line.trim_start().strip_prefix('%')?.trim_start();
    let rest = rest
        .strip_prefix("!TEX")
        .or_else(|| rest.strip_prefix("!TeX"))?;
    let (key, value) = rest.split_once('=')?;
    let value = value.trim();
    match key.trim().to_ascii_lowercase().as_str() {
        "root" => Some(Magic::Root(value)),
        "program" | "ts-program" => Some(match Engine::named(&value.to_ascii_lowercase()) {
            Some(engine) => Magic::Program(engine),
            None => Magic::UnknownProgram(value),
        }),
        _ => None,
    }
}
