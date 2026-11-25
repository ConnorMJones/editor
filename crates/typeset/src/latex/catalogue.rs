use std::collections::HashMap;

use model::latex::{InstallError, TexName};

pub const CONFIG_PACKAGE: &str = "00texlive.config";
pub const PLATFORM_SUFFIX: &str = ".ARCH";
pub const META_PREFIX: &str = "00texlive.";

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub const PLATFORM: Option<&str> = Some("x86_64-linux");
#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
pub const PLATFORM: Option<&str> = Some("aarch64-linux");
#[cfg(not(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
)))]
pub const PLATFORM: Option<&str> = None;

const IGNORED: [&str; 20] = [
    "shortdesc",
    "longdesc",
    "catalogue",
    "catalogue-alias",
    "catalogue-also",
    "catalogue-contact-announce",
    "catalogue-contact-bugs",
    "catalogue-contact-development",
    "catalogue-contact-home",
    "catalogue-contact-repository",
    "catalogue-contact-support",
    "catalogue-ctan",
    "catalogue-license",
    "catalogue-topics",
    "catalogue-version",
    "doccontainersize",
    "doccontainerchecksum",
    "srccontainersize",
    "srccontainerchecksum",
    "postaction",
];

pub struct Catalogue {
    pub release: u16,
    packages: Vec<Package>, // private: a PackageId is an index into this list.
    by_name: HashMap<Box<str>, PackageId>, // private: it must agree with `packages`.
    by_file: HashMap<TexName, Vec<PackageId>>, // private: it must agree with `packages`.
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackageId(u32); // private: only `Catalogue::parse` makes one, so it always names a package.

pub struct Package {
    pub name: Box<str>,
    pub revision: u32,
    pub category: Category,
    pub depends: Vec<PackageId>,
    pub contents: Contents,
    pub placement: Placement,
    pub actions: Vec<Action>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Package,
    Collection,
    Scheme,
    Core,
    Context,
    Documentation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contents {
    Archive(Archive),
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Archive {
    pub size: u64,
    pub sha512: [u8; 64],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Relocated,
    Rooted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Format(FormatRecipe),
    Map(MapKind, TexName),
    Hyphen(Hyphenation),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapKind {
    Map,
    Mixed,
    Kanji,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatRecipe {
    pub name: TexName,
    pub program: TexName,
    pub patterns: Vec<TexName>,
    pub options: Box<str>,
    pub mode: FormatMode,
    pub triggers: Vec<Box<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatMode {
    Enabled,
    Disabled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listed {
    Absent,
    Empty,
    Named(TexName),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hyphenation {
    pub name: TexName,
    pub synonyms: Vec<TexName>,
    pub left: u8,
    pub right: u8,
    pub file: TexName,
    pub patterns: Listed,
    pub exceptions: Listed,
    pub lua_special: Option<Box<str>>,
}

struct Stanza<'a> {
    line: usize,
    name: &'a str,
    revision: u32,
    category: Category,
    depends: Vec<(usize, &'a str)>,
    size: Option<u64>,
    checksum: Option<[u8; 64]>,
    placement: Placement,
    runfiles: Vec<TexName>,
    actions: Vec<Action>,
}

enum List {
    Run,
    Other,
    Nothing,
}

impl Catalogue {
    pub fn parse(text: &str) -> Result<Catalogue, InstallError> {
        let _span = tracing::info_span!("latex catalogue parse", bytes = text.len()).entered();
        let fail = |line: usize, reason: String| InstallError::Catalogue {
            line: line + 1,
            reason,
        };
        let mut stanzas: Vec<Stanza> = Vec::with_capacity(8_400);
        let mut current: Option<Stanza> = None;
        let mut list = List::Nothing;
        for (number, line) in text.lines().enumerate() {
            match (
                line.strip_prefix(' '),
                line.split_once(' '),
                current.as_mut(),
            ) {
                (_, _, _) if line.is_empty() => {
                    stanzas.extend(current.take());
                    list = List::Nothing;
                }
                (Some(file), _, Some(stanza)) => match list {
                    List::Run => {
                        let base = file
                            .split(' ')
                            .next()
                            .and_then(|path| path.rsplit('/').next());
                        match base.and_then(TexName::new) {
                            Some(name) => stanza.runfiles.push(name),
                            None => return Err(fail(number, format!("bad file line {file:?}"))),
                        }
                    }
                    List::Other => {}
                    List::Nothing => return Err(fail(number, "a file line outside a list".into())),
                },
                (Some(_), _, None) => {
                    return Err(fail(number, "a file line outside a package".into()));
                }
                (None, Some(("name", name)), None) => {
                    current = Some(Stanza {
                        line: number,
                        name,
                        revision: 0,
                        category: Category::Package,
                        depends: Vec::new(),
                        size: None,
                        checksum: None,
                        placement: Placement::Rooted,
                        runfiles: Vec::new(),
                        actions: Vec::new(),
                    });
                }
                (None, Some(("name", _)), Some(_)) => {
                    return Err(fail(
                        number,
                        "a package without the blank line before it".into(),
                    ));
                }
                (None, Some((key, value)), Some(stanza)) => {
                    list = List::Nothing;
                    match key {
                        "revision" => {
                            stanza.revision = (value.parse())
                                .map_err(|_| fail(number, format!("bad revision {value:?}")))?;
                        }
                        "category" => {
                            stanza.category = match value {
                                "Package" => Category::Package,
                                "Collection" => Category::Collection,
                                "Scheme" => Category::Scheme,
                                "TLCore" => Category::Core,
                                "ConTeXt" => Category::Context,
                                "Documentation" => Category::Documentation,
                                _ => {
                                    return Err(fail(
                                        number,
                                        format!("unknown category {value:?}"),
                                    ));
                                }
                            }
                        }
                        "depend" => stanza.depends.push((number, value)),
                        "relocated" => {
                            stanza.placement = match value {
                                "1" => Placement::Relocated,
                                "0" => Placement::Rooted,
                                _ => return Err(fail(number, format!("bad relocated {value:?}"))),
                            }
                        }
                        "containersize" => {
                            stanza.size = Some(
                                (value.parse())
                                    .map_err(|_| fail(number, format!("bad size {value:?}")))?,
                            );
                        }
                        "containerchecksum" => {
                            let mut sha512 = [0u8; 64];
                            let bad = || fail(number, format!("bad checksum {value:?}"));
                            match value.len() == 128 {
                                true => {}
                                false => return Err(bad()),
                            }
                            for (byte, pair) in sha512.iter_mut().zip(value.as_bytes().chunks(2)) {
                                let pair = std::str::from_utf8(pair).map_err(|_| bad())?;
                                *byte = u8::from_str_radix(pair, 16).map_err(|_| bad())?;
                            }
                            stanza.checksum = Some(sha512);
                        }
                        "runfiles" => list = List::Run,
                        "docfiles" | "srcfiles" | "binfiles" => list = List::Other,
                        "execute" => {
                            let read = || -> Result<Action, String> {
                                let (verb, rest) =
                                    value.split_once(char::is_whitespace).unwrap_or((value, ""));
                                let name = |value: &str| {
                                    TexName::new(value).ok_or_else(|| format!("bad name {value:?}"))
                                };
                                let mut fields: Vec<(&str, &str)> = Vec::with_capacity(8);
                                let mut left = rest.trim_start();
                                while !matches!(verb, "addMap" | "addMixedMap" | "addKanjiMap")
                                    && !left.is_empty()
                                {
                                    let (key, after) = (left.split_once('='))
                                        .ok_or_else(|| format!("expected key=value in {left:?}"))?;
                                    let (field, after) = match after.strip_prefix('"') {
                                        Some(quoted) => (quoted.split_once('"'))
                                            .ok_or_else(|| format!("unclosed quote in {left:?}"))?,
                                        None => (after.split_once(char::is_whitespace))
                                            .unwrap_or((after, "")),
                                    };
                                    fields.push((key.trim(), field));
                                    left = after.trim_start();
                                }
                                let get = |key: &str| {
                                    fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
                                };
                                let need = |key: &str| {
                                    get(key).ok_or_else(|| format!("{verb} without {key}"))
                                };
                                let list = |key: &str| -> Result<Vec<TexName>, String> {
                                    (get(key).unwrap_or(""))
                                        .split(',')
                                        .filter(|item| !item.is_empty())
                                        .map(name)
                                        .collect()
                                };
                                let listed = |key: &str| match get(key) {
                                    None => Ok(Listed::Absent),
                                    Some("") => Ok(Listed::Empty),
                                    Some(value) => name(value).map(Listed::Named),
                                };
                                match verb {
                                    "addMap" => Ok(Action::Map(MapKind::Map, name(rest.trim())?)),
                                    "addMixedMap" => {
                                        Ok(Action::Map(MapKind::Mixed, name(rest.trim())?))
                                    }
                                    "addKanjiMap" => {
                                        Ok(Action::Map(MapKind::Kanji, name(rest.trim())?))
                                    }
                                    "AddFormat" => Ok(Action::Format(FormatRecipe {
                                        name: name(need("name")?)?,
                                        program: name(need("engine")?)?,
                                        patterns: list("patterns")?,
                                        options: need("options")?.into(),
                                        mode: match get("mode") {
                                            Some("disabled") => FormatMode::Disabled,
                                            None => FormatMode::Enabled,
                                            Some(other) => {
                                                return Err(format!(
                                                    "unknown format mode {other:?}"
                                                ));
                                            }
                                        },
                                        triggers: (get("fmttriggers").unwrap_or(""))
                                            .split(',')
                                            .filter(|item| !item.is_empty())
                                            .map(Box::from)
                                            .collect(),
                                    })),
                                    "AddHyphen" => Ok(Action::Hyphen(Hyphenation {
                                        name: name(need("name")?)?,
                                        synonyms: list("synonyms")?,
                                        left: (need("lefthyphenmin")?.parse())
                                            .map_err(|_| "bad lefthyphenmin".to_owned())?,
                                        right: (need("righthyphenmin")?.parse())
                                            .map_err(|_| "bad righthyphenmin".to_owned())?,
                                        file: name(need("file")?)?,
                                        patterns: listed("file_patterns")?,
                                        exceptions: listed("file_exceptions")?,
                                        lua_special: get("luaspecial").map(Box::from),
                                    })),
                                    verb => Err(format!("unknown action {verb:?}")),
                                }
                            };
                            stanza
                                .actions
                                .push(read().map_err(|reason| fail(number, reason))?);
                        }

                        key if IGNORED.contains(&key) => {}
                        key => return Err(fail(number, format!("unknown key {key:?}"))),
                    }
                }
                (None, _, _) => return Err(fail(number, format!("unexpected line {line:?}"))),
            }
        }
        stanzas.extend(current.take());

        let by_name: HashMap<Box<str>, PackageId> = (stanzas.iter().enumerate())
            .map(|(index, stanza)| (stanza.name.into(), PackageId(index as u32)))
            .collect();
        let config = (stanzas.iter())
            .find(|stanza| stanza.name == CONFIG_PACKAGE)
            .ok_or_else(|| fail(0, format!("no {CONFIG_PACKAGE} package")))?;
        let release = (config.depends.iter())
            .find_map(|(_, depend)| depend.strip_prefix("release/"))
            .and_then(|year| year.parse().ok())
            .ok_or_else(|| fail(config.line, "no release year".into()))?;
        let mut packages = Vec::with_capacity(stanzas.len());
        let mut by_file: HashMap<TexName, Vec<PackageId>> = HashMap::with_capacity(160_000);
        for (index, stanza) in stanzas.into_iter().enumerate() {
            let mut depends = Vec::with_capacity(stanza.depends.len());
            for (line, depend) in stanza.depends {
                let meta = stanza.name.starts_with(META_PREFIX);
                let resolved = match (meta, depend.strip_suffix(PLATFORM_SUFFIX), PLATFORM) {
                    (true, _, _) => None,
                    (false, Some(base), Some(platform)) => {
                        by_name.get(format!("{base}.{platform}").as_str()).copied()
                    }
                    (false, Some(_), None) => None,
                    (false, None, _) => Some(
                        *by_name
                            .get(depend)
                            .ok_or_else(|| fail(line, format!("unknown package {depend:?}")))?,
                    ),
                };
                depends.extend(resolved);
            }
            let contents = match (stanza.size, stanza.checksum) {
                (Some(size), Some(sha512)) => Contents::Archive(Archive { size, sha512 }),
                (None, None) => Contents::Nothing,
                (Some(_), None) | (None, Some(_)) => {
                    return Err(fail(
                        stanza.line,
                        "a size without a checksum or the reverse".into(),
                    ));
                }
            };
            let id = PackageId(index as u32);
            for file in stanza.runfiles {
                by_file.entry(file).or_default().push(id);
            }
            packages.push(Package {
                name: stanza.name.into(),
                revision: stanza.revision,
                category: stanza.category,
                depends,
                contents,
                placement: stanza.placement,
                actions: stanza.actions,
            });
        }
        Ok(Catalogue {
            release,
            packages,
            by_name,
            by_file,
        })
    }

    pub fn package(&self, id: PackageId) -> &Package {
        &self.packages[id.0 as usize]
    }

    pub fn named(&self, name: &str) -> Option<PackageId> {
        self.by_name.get(name).copied()
    }

    pub fn provider(&self, file: &TexName) -> Option<PackageId> {
        let providers = self.by_file.get(file)?;
        let platform = |id: &&PackageId| self.package(**id).name.contains('.');
        (providers.iter().find(|id| !platform(id)))
            .or_else(|| providers.first())
            .copied()
    }

    pub fn closure(&self, roots: &[PackageId]) -> Vec<PackageId> {
        let mut seen = vec![false; self.packages.len()];
        let mut todo: Vec<PackageId> = roots.to_vec();
        let mut out = Vec::new();
        while let Some(id) = todo.pop() {
            match std::mem::replace(&mut seen[id.0 as usize], true) {
                true => {}
                false => {
                    out.push(id);
                    todo.extend(&self.package(id).depends);
                }
            }
        }
        out.sort_unstable();
        out
    }

    pub fn ids(&self) -> impl Iterator<Item = PackageId> + '_ {
        (0..self.packages.len() as u32).map(PackageId)
    }
}
