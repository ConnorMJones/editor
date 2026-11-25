use std::path::{Path, PathBuf};

use model::latex::Program;

use crate::latex::tree::Binaries;

pub const ENV: &str = "EDT_TEX_BIN";

#[derive(Clone)]
pub struct Programs {
    dir: PathBuf, // private: every program of `Program::ALL` is a file in it. Only `find` makes one.
}

#[derive(Clone)]
pub enum Source {
    Provided(Programs),
    Tree,
}

#[derive(Debug, thiserror::Error)]
#[error("{} has no {program}", .dir.display())]
pub struct MissingProgram {
    pub dir: PathBuf,
    pub program: &'static str,
}

impl Programs {
    pub fn find(dir: PathBuf) -> Result<Programs, MissingProgram> {
        match Program::ALL
            .into_iter()
            .find(|program| !dir.join(program.file()).is_file())
        {
            Some(program) => Err(MissingProgram {
                dir,
                program: program.file(),
            }),
            None => Ok(Programs { dir }),
        }
    }

    pub fn path(&self, program: Program) -> PathBuf {
        self.dir.join(program.file())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Source {
    pub fn from_env() -> Result<Source, MissingProgram> {
        match std::env::var_os(ENV) {
            Some(dir) => Programs::find(PathBuf::from(dir)).map(Source::Provided),
            None => Ok(Source::Tree),
        }
    }

    pub fn binaries(&self) -> Binaries {
        match self {
            Source::Provided(_) => Binaries::Provided,
            Source::Tree => Binaries::FromTree,
        }
    }
}
