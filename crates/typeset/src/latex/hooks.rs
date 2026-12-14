use std::path::Path;

use model::latex::{TexName, Wanted};
use model::typeset::{Diagnostic, LineColumn, Origin, SourceFile, Warning, WarningKind};

pub const HOOKS: &str = include_str!("edt-hooks.tex");
pub const FILE: &str = "edt-hooks.tex";
pub const RECORD: &str = "edt|";
pub const BABEL_OPTION: &str = "Package babel Error: Unknown option ";
pub const METRIC: &str = " not loadable: Metric (TFM) file not found";
pub const PDFTEX_ERROR: &str = "!pdfTeX error: ";
pub const REFERENCES: [&str; 5] = [
    "Reference `",
    "Citation `",
    "undefined references",
    "undefined citations",
    "Label",
];
pub const BOXES: [&str; 2] = ["Overfull \\", "Underfull \\"];
pub const CONSEQUENCES: [&str; 2] = [
    "Emergency stop.",
    " ==> Fatal error occurred, no output PDF file produced!",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub errors: Vec<Diagnostic>,
    pub warnings: Vec<Warning>,
    pub wanted: Vec<Wanted>,
}

pub fn read(output: &str, root: &Path, tree: &Path) -> Report {
    let _span = tracing::info_span!("latex report", bytes = output.len()).entered();
    let mut report = Report::default();
    let mut stack: Vec<&str> = Vec::new();
    let file_of = |name: &str| source_file(Path::new(name), root, tree);
    let at = |file: &str, line: usize| {
        let place = LineColumn {
            line: line.saturating_sub(1),
            column: 0,
        };
        Origin::Span {
            file: file_of(file),
            start: place,
            end: place,
        }
    };
    let diagnostic = |origin: Origin, message: &str| Diagnostic {
        origin,
        message: message.trim().to_owned(),
        hints: Vec::new(),
    };
    for line in output.lines() {
        match line
            .strip_prefix(RECORD)
            .map(|record| record.splitn(4, '|').collect::<Vec<_>>())
        {
            Some(fields) => match fields.as_slice() {
                ["open", file, _, _] => stack.push(file),
                ["close", _, _, _] => {
                    stack.pop();
                }
                ["warning", file, number, message] => report.warnings.push(Warning {
                    kind: (REFERENCES.iter())
                        .find(|fragment| message.contains(*fragment))
                        .map_or(WarningKind::General, |_| WarningKind::References),
                    diagnostic: diagnostic(at(file, number.parse().unwrap_or(0)), message),
                }),
                ["missing", _, _, name] => {
                    report.wanted.extend(TexName::new(name).map(Wanted::File))
                }
                _ => tracing::warn!(line, "an unknown edt record"),
            },
            None => {
                let located =
                    (line.match_indices(": ").map(|(index, _)| index)).find_map(|index| {
                        let (place, message) = line.split_at(index);
                        let (file, number) = place.rsplit_once(':')?;
                        let number: usize = number.parse().ok()?;
                        Some((file, number, &message[2..]))
                    });
                match (
                    located,
                    line.strip_prefix(PDFTEX_ERROR),
                    line.strip_prefix('!'),
                ) {
                    (Some((file, number, message)), _, _) => {
                        let wanted =
                            match (message.strip_prefix(BABEL_OPTION), message.find(METRIC)) {
                                (Some(option), _) => {
                                    let option = option.trim_end_matches('.');
                                    TexName::new(option.trim_matches(['\'', '`']))
                                        .map(Wanted::Language)
                                }
                                (None, Some(end)) => (message[..end].split_once('='))
                                    .and_then(|(_, font)| font.split_whitespace().next())
                                    .and_then(TexName::new)
                                    .map(Wanted::Metric),
                                (None, None) => None,
                            };
                        match wanted {
                            Some(wanted) => report.wanted.push(wanted),
                            None => report.errors.push(diagnostic(at(file, number), message)),
                        }
                    }
                    (None, Some(error), _) => {
                        let font = (error.split_once(": Font "))
                            .and_then(|(_, rest)| rest.split_whitespace().next())
                            .filter(|_| error.ends_with(" not found"))
                            .and_then(TexName::new);
                        match font {
                            Some(font) => report.wanted.push(Wanted::Mapped(font)),
                            None => report.errors.push(diagnostic(Origin::Detached, error)),
                        }
                    }
                    (None, None, Some(message)) => {
                        match CONSEQUENCES.contains(&message.trim_start()) {
                            true => {}
                            false => report.errors.push(diagnostic(Origin::Detached, message)),
                        }
                    }
                    (None, None, None) => {
                        let boxed = BOXES.iter().find(|start| line.starts_with(*start));
                        match (boxed, line.rsplit_once(" line")) {
                            (Some(_), Some((_, lines))) => {
                                let number = (lines.trim_start_matches('s').trim())
                                    .split("--")
                                    .next()
                                    .and_then(|first| first.parse().ok())
                                    .unwrap_or(0);
                                let origin = match stack.last() {
                                    Some(file) => at(file, number),
                                    None => Origin::Detached,
                                };
                                report.warnings.push(Warning {
                                    kind: WarningKind::Layout,
                                    diagnostic: diagnostic(origin, line),
                                });
                            }
                            (Some(_), None) | (None, _) => {}
                        }
                    }
                }
            }
        }
    }
    report.wanted.dedup();
    report.warnings.sort_by_key(|warning| warning.kind);
    report
}

// A path TeX names is the project's when it is under the root or found from it; else the tree's.
pub fn source_file(name: &Path, root: &Path, tree: &Path) -> SourceFile {
    let path = name.strip_prefix("./").unwrap_or(name);
    match (path.is_absolute(), path.starts_with(tree)) {
        (true, true) => SourceFile::TexTree(path.to_owned()),
        (true, false) => match path.strip_prefix(root) {
            Ok(inside) => SourceFile::Project(root.join(inside)),
            Err(_) => SourceFile::TexTree(path.to_owned()),
        },
        (false, _) => match root.join(path).is_file() {
            true => SourceFile::Project(root.join(path)),
            false => SourceFile::TexTree(path.to_owned()),
        },
    }
}
