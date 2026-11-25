use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use model::latex::{Engine, InstallError, Mirror, Program, Progress, TexName, Wanted};
use sha2::{Digest, Sha512};

use crate::latex::catalogue::{
    Action, Catalogue, Contents, FormatMode, PLATFORM, PackageId, Placement,
};
use crate::latex::programs::{Programs, Source};
use crate::latex::setup;

pub const BASE: [&str; 4] = [
    "collection-latexrecommended",
    "collection-fontsrecommended",
    "latex-bin",
    "xetex",
];
pub const CATALOGUE: &str = "tlpkg/texlive.tlpdb";
pub const CATALOGUE_REMOTE: &str = "tlpkg/texlive.tlpdb.xz";
pub const INSTALLED: &str = "tlpkg/edt-installed";
pub const MIRROR: &str = "tlpkg/edt-mirror";
pub const CATALOGUE_LIMIT: u64 = 64 << 20;
pub const LANGUAGES: &str = "texmf-var/tex/generic/config";
pub const LANGUAGE_HEADS: &str = "texmf-dist/tex/generic/config";
pub const PDFTEX_MAP: &str = "texmf-var/fonts/map/pdftex/updmap/pdftex.map";

pub struct Tree {
    pub root: PathBuf,
    pub catalogue: Catalogue,
    pub mirror: Resolved,
    installed: BTreeMap<PackageId, u32>, // private: it must match the files on disk. Only the methods of `Tree` change it.
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    Http(String),
    Folder(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binaries {
    Provided,
    FromTree,
}

pub struct Installed {
    pub packages: Vec<PackageId>,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProvideError {
    #[error("no TeX Live package provides {0}")]
    NoProvider(Wanted),
    #[error("{0} is still missing after installing its package")]
    StillMissing(Wanted),
    #[error("installing {}: {error}", .names.join(", "))]
    Install {
        names: Vec<String>,
        error: InstallError,
    },
}

impl Resolved {
    pub fn resolve(mirror: &Mirror) -> Result<Resolved, InstallError> {
        match mirror {
            Mirror::Folder(dir) => Ok(Resolved::Folder(dir.clone())),
            Mirror::Http(url) => {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .max_redirects(0)
                    .build()
                    .into();
                let fail = |reason: String| InstallError::Fetch {
                    url: url.clone(),
                    reason,
                };
                let response = agent
                    .get(url)
                    .call()
                    .map_err(|error| fail(error.to_string()))?;
                let location = response.headers().get("location");
                match (response.status().is_redirection(), location) {
                    (true, Some(location)) => {
                        let location =
                            location.to_str().map_err(|error| fail(error.to_string()))?;
                        match location.ends_with('/') {
                            true => Ok(Resolved::Http(location.to_owned())),
                            false => Ok(Resolved::Http(format!("{location}/"))),
                        }
                    }
                    (true, None) => Err(fail("a redirect without a location".into())),
                    (false, _) => Ok(Resolved::Http(url.clone())),
                }
            }
        }
    }

    pub fn fetch(&self, rel: &str, limit: u64) -> Result<Vec<u8>, InstallError> {
        match self {
            Resolved::Folder(dir) => {
                let path = dir.join(rel);
                std::fs::read(&path).map_err(|error| InstallError::Fetch {
                    url: path.display().to_string(),
                    reason: error.to_string(),
                })
            }
            Resolved::Http(base) => {
                let url = format!("{base}{rel}");
                let fail = |reason: String| InstallError::Fetch {
                    url: url.clone(),
                    reason,
                };
                let response = ureq::get(&url)
                    .call()
                    .map_err(|error| fail(error.to_string()))?;
                (response.into_body().with_config())
                    .limit(limit)
                    .read_to_vec()
                    .map_err(|error| fail(error.to_string()))
            }
        }
    }
}

impl Tree {
    pub fn open(root: &Path) -> Result<Option<Tree>, InstallError> {
        let read = |rel: &str| match std::fs::read_to_string(root.join(rel)) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(disk(&root.join(rel), error)),
        };
        let (Some(text), Some(installed), Some(mirror)) =
            (read(CATALOGUE)?, read(INSTALLED)?, read(MIRROR)?)
        else {
            return Ok(None);
        };
        let catalogue = Catalogue::parse(&text)?;
        let installed = by_name(&catalogue, &installed, &root.join(INSTALLED))?;
        let mirror = match mirror.trim() {
            url if url.starts_with("http://") || url.starts_with("https://") => {
                Resolved::Http(url.to_owned())
            }
            dir => Resolved::Folder(PathBuf::from(dir)),
        };
        Ok(Some(Tree {
            root: root.to_owned(),
            catalogue,
            mirror,
            installed,
        }))
    }

    pub fn create(
        root: PathBuf,
        mirror: &Mirror,
        source: Source,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(Tree, Programs), InstallError> {
        let _span = tracing::info_span!("latex tree create").entered();
        let mirror = Resolved::resolve(mirror)?;
        progress(Progress::Catalogue);
        let catalogue = fetch_catalogue(&mirror, &root)?;
        let base = (BASE.iter())
            .map(|name| {
                catalogue
                    .named(name)
                    .ok_or_else(|| InstallError::Catalogue {
                        line: 0,
                        reason: format!("no {name} package"),
                    })
            })
            .collect::<Result<Vec<PackageId>, InstallError>>()?;
        let mut tree = Tree {
            root,
            catalogue,
            mirror,
            installed: BTreeMap::new(),
        };
        let mirror = match &tree.mirror {
            Resolved::Http(url) => url.clone(),
            Resolved::Folder(dir) => dir.display().to_string(),
        };
        write(&tree.root.join(MIRROR), &mirror)?;
        let binaries = match source {
            Source::Provided(_) => Binaries::Provided,
            Source::Tree => Binaries::FromTree,
        };
        let changed = tree.unpack(&base, binaries, progress)?;
        let programs = match (source, PLATFORM) {
            (Source::Provided(programs), _) => programs,
            (Source::Tree, Some(platform)) => Programs::find(tree.root.join("bin").join(platform))
                .map_err(|error| InstallError::Program {
                    program: error.program,
                    reason: error.to_string(),
                })?,
            (Source::Tree, None) => {
                return Err(InstallError::Program {
                    program: Program::PdfTex.file(),
                    reason: "TeX Live has no binaries for this platform".into(),
                });
            }
        };
        tree.refresh(&changed.packages, &programs, progress)?;
        Ok((tree, programs))
    }

    pub fn install(
        &mut self,
        wanted: &[PackageId],
        programs: &Programs,
        binaries: Binaries,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Installed, InstallError> {
        let _span = tracing::info_span!("latex tree install", wanted = wanted.len()).entered();
        let changed = self.unpack(wanted, binaries, progress)?;
        self.refresh(&changed.packages, programs, progress)?;
        Ok(changed)
    }

    pub fn refetch(&mut self, progress: &mut dyn FnMut(Progress)) -> Result<(), InstallError> {
        let _span = tracing::info_span!("latex catalogue refetch").entered();
        progress(Progress::Catalogue);
        let catalogue = fetch_catalogue(&self.mirror, &self.root)?;
        match catalogue.release == self.catalogue.release {
            true => {}
            false => {
                return Err(InstallError::Release {
                    mirror: catalogue.release,
                    tree: self.catalogue.release,
                });
            }
        }
        let names: String = (self.installed.iter())
            .map(|(id, revision)| format!("{} {revision}\n", self.catalogue.package(*id).name))
            .collect();
        self.installed = by_name(&catalogue, &names, &self.root.join(INSTALLED))?;
        self.catalogue = catalogue;
        Ok(())
    }

    pub fn has(&self, id: PackageId) -> bool {
        self.installed.contains_key(&id)
    }

    pub fn ready(
        root: PathBuf,
        mirror: &Mirror,
        source: &Source,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(Tree, Programs), InstallError> {
        match Tree::open(&root)? {
            Some(tree) => {
                let programs = match (source, PLATFORM) {
                    (Source::Provided(programs), _) => programs.clone(),
                    (Source::Tree, Some(platform)) => {
                        Programs::find(tree.root.join("bin").join(platform)).map_err(|error| {
                            InstallError::Program {
                                program: error.program,
                                reason: error.to_string(),
                            }
                        })?
                    }
                    (Source::Tree, None) => {
                        return Err(InstallError::Program {
                            program: "pdftex",
                            reason: "TeX Live has no binaries for this platform".into(),
                        });
                    }
                };
                Ok((tree, programs))
            }
            None => Tree::create(root, mirror, source.clone(), progress),
        }
    }

    pub fn provide(
        &mut self,
        wanted: &[Wanted],
        programs: &Programs,
        binaries: Binaries,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Installed, ProvideError> {
        let mut names: Vec<String> = Vec::with_capacity(wanted.len());
        for want in wanted {
            let file = match want {
                Wanted::File(name) => Some(name.clone()),
                Wanted::Metric(font) | Wanted::Mapped(font) => TexName::new(&format!("{font}.tfm")),
                Wanted::Language(language) => TexName::new(&format!("{language}.ldf")),
            };
            match file.and_then(|name| self.catalogue.provider(&name)) {
                Some(id) if !self.has(id) => {
                    names.push(self.catalogue.package(id).name.to_string())
                }
                Some(_) => return Err(ProvideError::StillMissing(want.clone())),
                None => return Err(ProvideError::NoProvider(want.clone())),
            }
        }
        names.sort_unstable();
        names.dedup();
        let installed = self.refetch(progress).and_then(|()| {
            let ids: Vec<PackageId> = (names.iter())
                .filter_map(|name| self.catalogue.named(name))
                .collect();
            self.install(&ids, programs, binaries, progress)
        });
        installed.map_err(|error| ProvideError::Install { names, error })
    }

    pub fn env(&self) -> [(&'static str, PathBuf); 9] {
        let root = &self.root;
        [
            ("TEXMFROOT", root.clone()),
            ("TEXMFDIST", root.join("texmf-dist")),
            ("TEXMFVAR", root.join("texmf-var")),
            ("TEXMFSYSVAR", root.join("texmf-var")),
            ("TEXMFCONFIG", root.join("texmf-config")),
            ("TEXMFSYSCONFIG", root.join("texmf-config")),
            ("TEXMFLOCAL", root.join("texmf-local")),
            ("TEXMFHOME", root.join("home")),
            ("TEXMFCNF", root.join("texmf-dist/web2c")),
        ]
    }

    fn unpack(
        &mut self,
        wanted: &[PackageId],
        binaries: Binaries,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Installed, InstallError> {
        let _span = tracing::info_span!("latex unpack").entered();
        let platform_suffix = PLATFORM.map(|platform| format!(".{platform}"));
        let missing: Vec<PackageId> = (self.catalogue.closure(wanted).into_iter())
            .filter(|id| !self.installed.contains_key(id))
            .filter(|id| {
                let name = &self.catalogue.package(*id).name;
                match (binaries, &platform_suffix) {
                    (Binaries::Provided, Some(suffix)) => !name.ends_with(suffix.as_str()),
                    (Binaries::Provided, None) | (Binaries::FromTree, _) => true,
                }
            })
            .collect();
        let total: u64 = (missing.iter())
            .map(|id| match self.catalogue.package(*id).contents {
                Contents::Archive(archive) => archive.size,
                Contents::Nothing => 0,
            })
            .sum();
        let mut done = 0;
        progress(Progress::Fetching { done, total });
        for id in &missing {
            let package = self.catalogue.package(*id);
            match package.contents {
                Contents::Nothing => {}
                Contents::Archive(archive) => {
                    let name = package.name.to_string();
                    let bytes =
                        (self.mirror).fetch(&format!("archive/{name}.tar.xz"), archive.size)?;
                    match Sha512::digest(&bytes).as_slice() == archive.sha512 {
                        true => {}
                        false => return Err(InstallError::Checksum { package: name }),
                    }
                    let dest = match package.placement {
                        Placement::Relocated => self.root.join("texmf-dist"),
                        Placement::Rooted => self.root.clone(),
                    };
                    let unpack = |reason: std::io::Error| InstallError::Unpack {
                        package: name.clone(),
                        reason: reason.to_string(),
                    };
                    std::fs::create_dir_all(&dest).map_err(unpack)?;
                    let xz = lzma_rust2::XzReader::new(bytes.as_slice(), true);
                    tar::Archive::new(xz).unpack(&dest).map_err(unpack)?;
                    done += archive.size;
                    progress(Progress::Fetching { done, total });
                }
            }
            self.installed.insert(*id, package.revision);
        }
        let names: String = (self.installed.iter())
            .map(|(id, revision)| format!("{} {revision}\n", self.catalogue.package(*id).name))
            .collect();
        write(&self.root.join(INSTALLED), &names)?;
        Ok(Installed {
            packages: missing,
            bytes: total,
        })
    }

    fn refresh(
        &mut self,
        changed: &[PackageId],
        programs: &Programs,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(), InstallError> {
        let _span = tracing::info_span!("latex refresh", changed = changed.len()).entered();
        progress(Progress::Indexing);
        let root = &self.root;
        let installed: Vec<PackageId> = self.installed.keys().copied().collect();
        let head = |file: &str| {
            let path = root.join(LANGUAGE_HEADS).join(file);
            std::fs::read_to_string(&path).map_err(|error| disk(&path, error))
        };
        let (dat, def, lua) = (
            head("language.us")?,
            head("language.us.def")?,
            head("language.us.lua")?,
        );
        let languages = setup::languages(
            &self.catalogue,
            &installed,
            setup::Heads {
                dat: &dat,
                def: &def,
                lua: &lua,
            },
        );
        write(&root.join(LANGUAGES).join("language.dat"), &languages.dat)?;
        write(&root.join(LANGUAGES).join("language.def"), &languages.def)?;
        write(
            &root.join(LANGUAGES).join("language.dat.lua"),
            &languages.lua,
        )?;
        let mut maps: HashMap<String, PathBuf> = HashMap::new();
        let mut dirs = vec![root.join("texmf-dist/fonts/map")];
        while let Some(dir) = dirs.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(disk(&dir, error)),
            };
            for entry in entries {
                let path = entry.map_err(|error| disk(&dir, error))?.path();
                match (
                    path.is_dir(),
                    path.file_name().and_then(|name| name.to_str()),
                ) {
                    (true, _) => dirs.push(path),
                    (false, Some(name)) => {
                        maps.entry(name.to_owned()).or_insert(path);
                    }
                    (false, None) => {}
                }
            }
        }
        let declared = setup::declared_maps(&self.catalogue, &installed);
        let mut read = |map: &model::latex::TexName| {
            (maps.get(map.as_str())).and_then(|path| std::fs::read_to_string(path).ok())
        };
        write(
            &root.join(PDFTEX_MAP),
            &setup::pdftex_map(&declared, &mut read),
        )?;
        for tree in ["texmf-dist", "texmf-var"] {
            let dir = root.join(tree);
            std::fs::create_dir_all(&dir).map_err(|error| disk(&dir, error))?;
            write(&dir.join("ls-R"), &setup::file_index(&dir)?)?;
        }
        let languages_changed = (changed.iter()).any(|id| {
            (self.catalogue.package(*id).actions.iter())
                .any(|action| matches!(action, Action::Hyphen(_)))
        });
        let changed_names: Vec<&str> = (changed.iter())
            .map(|id| &*self.catalogue.package(*id).name)
            .collect();
        let env = self.env();
        let path = std::env::join_paths(
            std::iter::once(programs.dir().to_owned()).chain(
                std::env::var_os("PATH")
                    .iter()
                    .flat_map(std::env::split_paths),
            ),
        )
        .map_err(|error| disk(programs.dir(), std::io::Error::other(error)))?;
        let recipes: Vec<(Engine, &crate::latex::catalogue::FormatRecipe)> = (Engine::ALL
            .into_iter())
        .filter_map(|engine| {
            let recipe = (installed.iter())
                .flat_map(|id| &self.catalogue.package(*id).actions)
                .find_map(|action| match action {
                    Action::Format(recipe) if recipe.name.as_str() == engine.format() => {
                        Some(recipe)
                    }
                    Action::Format(_) | Action::Map(..) | Action::Hyphen(_) => None,
                })?;
            Some((engine, recipe))
        })
        .filter(|(_, recipe)| recipe.mode == FormatMode::Enabled)
        .collect();
        let builds: Vec<(Engine, PathBuf)> = (recipes.iter())
            .filter_map(|(engine, recipe)| {
                let dir = root.join("texmf-var/web2c").join(engine.program().file());
                let format = dir.join(format!("{}.fmt", engine.format()));
                let stale = !format.is_file()
                    || languages_changed
                    || (recipe.triggers.iter()).any(|trigger| changed_names.contains(&&**trigger));
                stale.then_some((*engine, dir))
            })
            .collect();
        for (engine, _) in &builds {
            progress(Progress::Format(*engine));
        }
        std::thread::scope(|scope| {
            let runs: Vec<_> = (builds.iter())
                .map(|(engine, dir)| {
                    let recipe = recipes.iter().find(|(e, _)| e == engine).map(|(_, r)| *r);
                    let (env, path) = (&env, &path);
                    scope.spawn(move || -> Result<(), InstallError> {
                        let _span =
                            tracing::info_span!("latex format", format = engine.format()).entered();
                        let recipe = recipe.expect("builds come from recipes");
                        std::fs::create_dir_all(dir).map_err(|error| disk(dir, error))?;
                        let name = engine.format();
                        let status = Command::new(programs.path(engine.program()))
                            .current_dir(dir)
                            .envs(env.iter().map(|(key, value)| (*key, value)))
                            .env("PATH", path)
                            .args(["-ini", "-interaction=nonstopmode"])
                            .arg(format!("-jobname={name}"))
                            .arg(format!("-progname={name}"))
                            .args(recipe.options.split_whitespace())
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .map_err(|error| InstallError::Program {
                                program: engine.program().file(),
                                reason: error.to_string(),
                            })?;
                        match (status.success(), dir.join(format!("{name}.fmt")).is_file()) {
                            (true, true) => Ok(()),
                            (true, false) | (false, _) => Err(InstallError::Format {
                                format: name,
                                log: dir.join(format!("{name}.log")),
                            }),
                        }
                    })
                })
                .collect();
            (runs.into_iter())
                .map(|run| run.join().expect("a format build does not panic"))
                .collect::<Result<(), InstallError>>()
        })?;
        let var = root.join("texmf-var");
        write(&var.join("ls-R"), &setup::file_index(&var)?)?;
        Ok(())
    }
}

fn fetch_catalogue(mirror: &Resolved, root: &Path) -> Result<Catalogue, InstallError> {
    let _span = tracing::info_span!("latex catalogue fetch").entered();
    let packed = mirror.fetch(CATALOGUE_REMOTE, CATALOGUE_LIMIT)?;
    let mut text = String::with_capacity(packed.len() * 8);
    (lzma_rust2::XzReader::new(packed.as_slice(), true))
        .read_to_string(&mut text)
        .map_err(|error| InstallError::Unpack {
            package: CATALOGUE_REMOTE.into(),
            reason: error.to_string(),
        })?;
    let catalogue = Catalogue::parse(&text)?;
    write(&root.join(CATALOGUE), &text)?;
    Ok(catalogue)
}

fn by_name(
    catalogue: &Catalogue,
    text: &str,
    path: &Path,
) -> Result<BTreeMap<PackageId, u32>, InstallError> {
    (text.lines())
        .map(|line| {
            let (name, revision) = line
                .split_once(' ')
                .ok_or_else(|| disk(path, std::io::Error::other(format!("bad line {line:?}"))))?;
            let id = catalogue.named(name).ok_or_else(|| {
                disk(
                    path,
                    std::io::Error::other(format!("{name} is not in the catalogue")),
                )
            })?;
            let revision = revision.parse().map_err(|_| {
                disk(
                    path,
                    std::io::Error::other(format!("bad revision in {line:?}")),
                )
            })?;
            Ok((id, revision))
        })
        .collect()
}

fn write(path: &Path, text: &str) -> Result<(), InstallError> {
    let dir = path.parent().unwrap_or(path);
    std::fs::create_dir_all(dir).map_err(|error| disk(dir, error))?;
    let temporary = path.with_extension("edt-new");
    std::fs::write(&temporary, text).map_err(|error| disk(&temporary, error))?;
    std::fs::rename(&temporary, path).map_err(|error| disk(path, error))
}

fn disk(path: &Path, error: std::io::Error) -> InstallError {
    InstallError::Disk {
        path: path.to_owned(),
        reason: error.to_string(),
    }
}
