use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

pub const EXTENSION: &str = "tex";
pub const INPUTS: [&str; 3] = ["input", "include", "subfile"];
pub const SUBFILES: &str = "subfiles";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Class {
    Main,
    Subfile { main: String },
    Part,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TexFile {
    pub class: Class,
    pub inputs: Vec<String>,
}

pub fn scan(text: &str) -> TexFile {
    let mut class = None;
    let mut inputs = Vec::new();
    for line in text.lines() {
        let line = uncommented(line);
        let starts =
            (line.match_indices('\\').map(|(at, _)| at)).filter(|at| !line[..*at].ends_with('\\'));
        for at in starts {
            let rest = &line[at + 1..];
            let name_end = rest
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(rest.len());
            let (name, rest) = rest.split_at(name_end);
            let (options, argument) = call(rest);
            match (name, argument) {
                ("documentclass", Some(argument)) => {
                    class = class.or(Some(match (argument, options) {
                        (SUBFILES, Some(main)) => Class::Subfile {
                            main: main.trim().to_owned(),
                        },
                        _ => Class::Main,
                    }))
                }
                (name, Some(argument)) if INPUTS.contains(&name) => {
                    inputs.push(argument.trim().to_owned())
                }
                _ => {}
            }
        }
    }
    TexFile {
        class: class.unwrap_or(Class::Part),
        inputs,
    }
}

pub fn mains_of(file: &Path, files: &HashMap<PathBuf, TexFile>) -> Vec<PathBuf> {
    let mut mains: Vec<PathBuf> = (files.iter())
        .filter(|(main, tex)| tex.class == Class::Main && reaches(main, file, files))
        .map(|(main, _)| main.clone())
        .collect();
    mains.sort_unstable();
    mains
}

pub fn lexical(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normal.pop();
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normal.push(component)
            }
        }
    }
    normal
}

pub fn source(dir: &Path, name: &str, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let plain = lexical(&dir.join(name));
    let mut with = plain.clone().into_os_string();
    with.push(".");
    with.push(EXTENSION);
    let with = PathBuf::from(with);
    [with, plain].into_iter().find(|path| exists(path))
}

fn reaches(main: &Path, file: &Path, files: &HashMap<PathBuf, TexFile>) -> bool {
    let dir = main.parent().unwrap_or(main);
    let mut seen: HashSet<PathBuf> = HashSet::from([main.to_owned()]);
    let mut queue = vec![main.to_owned()];
    while let Some(next) = queue.pop() {
        let inputs = files
            .get(&next)
            .map(|tex| tex.inputs.as_slice())
            .unwrap_or(&[]);
        for name in inputs {
            match source(dir, name, |path| files.contains_key(path)) {
                Some(target) if target == file => return true,
                Some(target) if seen.insert(target.clone()) => queue.push(target),
                Some(_) | None => {}
            }
        }
    }
    false
}

fn uncommented(line: &str) -> &str {
    let comment =
        (line.match_indices('%').map(|(at, _)| at)).find(|at| !line[..*at].ends_with('\\'));
    &line[..comment.unwrap_or(line.len())]
}

fn call(rest: &str) -> (Option<&str>, Option<&str>) {
    let rest = rest.trim_start();
    let (options, rest) = match rest
        .strip_prefix('[')
        .and_then(|inner| inner.split_once(']'))
    {
        Some((options, rest)) => (Some(options), rest.trim_start()),
        None => (None, rest),
    };
    let argument = match rest.strip_prefix('{') {
        Some(inner) => inner.split_once('}').map(|(argument, _)| argument),
        None => rest
            .split_whitespace()
            .next()
            .filter(|word| !word.is_empty()),
    };
    (options, argument)
}
