use std::path::Path;

use crate::geom::{Point, Surface};
use crate::latex::sources::lexical;
use crate::sheet::{PageIndex, Spot};
use crate::typeset::{Jump, LineColumn, SourceFile};

pub const SP_PER_PT: f32 = 65536.0;
pub const BP_PER_PT: f32 = 72.0 / 72.27;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SyncTex {
    pub inputs: Vec<(u32, SourceFile)>,
    pub pages: Vec<Vec<Record>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Record {
    pub shape: Shape,
    pub input: u32,
    pub line: u32,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    Line { width: f32, height: f32, depth: f32 },
    Point,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub at: Spot,
    pub fit: Fit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    Exact,
    Nearest,
}

pub fn parse(text: &str, classify: impl Fn(&Path) -> SourceFile) -> SyncTex {
    let mut synctex = SyncTex::default();
    let (mut unit, mut magnification, mut offset) = (1.0_f32, 1000.0_f32, (0.0_f32, 0.0_f32));
    let mut page: Option<usize> = None;
    for line in text.lines() {
        let scale = unit * magnification / 1000.0 / SP_PER_PT * BP_PER_PT;
        let mut chars = line.chars();
        let (kind, rest) = (chars.next(), chars.as_str());
        match (kind, page) {
            (Some('{'), _) => {
                page = rest
                    .parse::<usize>()
                    .ok()
                    .and_then(|sheet| sheet.checked_sub(1));
                match page {
                    Some(index) if index >= synctex.pages.len() => {
                        synctex.pages.resize_with(index + 1, Vec::new)
                    }
                    Some(_) | None => {}
                }
            }
            (Some('}'), _) => page = None,
            (Some(kind @ ('(' | 'h' | 'x' | 'k' | 'g' | '$')), Some(index)) => {
                let record = (|| {
                    let mut parts = rest.split(':');
                    let (input, line) = parts.next()?.split_once(',')?;
                    let (x, y) = parts.next()?.split_once(',')?;
                    let point = |value: &str, shift: f32| {
                        Some((value.parse::<i32>().ok()? as f32 + shift) * scale)
                    };
                    let shape = match kind {
                        '(' | 'h' => {
                            let mut sizes = parts.next()?.split(',');
                            let mut size =
                                || Some(sizes.next()?.parse::<i32>().ok()? as f32 * scale);
                            Shape::Line {
                                width: size()?,
                                height: size()?,
                                depth: size()?,
                            }
                        }
                        _ => Shape::Point,
                    };
                    Some(Record {
                        shape,
                        input: input.parse().ok()?,
                        line: line.parse().ok()?,
                        x: point(x, offset.0)?,
                        y: point(y, offset.1)?,
                    })
                })();
                synctex.pages[index].extend(record);
            }
            (Some(_) | None, _) => {
                let number = |value: &str| value.trim().parse::<f32>().ok();
                match line.split_once(':') {
                    Some(("Input", rest)) => match rest.split_once(':') {
                        Some((tag, path)) => (synctex.inputs).extend(
                            tag.parse()
                                .ok()
                                .map(|tag| (tag, classify(&lexical(Path::new(path))))),
                        ),
                        None => {}
                    },
                    Some(("Unit", value)) => unit = number(value).unwrap_or(unit),
                    Some(("Magnification", value)) => {
                        magnification = number(value).unwrap_or(magnification)
                    }
                    Some(("X Offset", value)) => offset.0 = number(value).unwrap_or(0.0),
                    Some(("Y Offset", value)) => offset.1 = number(value).unwrap_or(0.0),
                    Some(_) | None => {}
                }
            }
        }
    }
    synctex
}

impl SyncTex {
    pub fn source(&self, page: PageIndex, at: Point<Surface>) -> Option<Jump> {
        let (x, y) = (at.x, at.y);
        let records = self.pages.get(page.0)?;
        let around = (records.iter())
            .filter_map(|record| match record.shape {
                Shape::Line {
                    width,
                    height,
                    depth,
                } if (record.x..=record.x + width).contains(&x)
                    && (record.y - height..=record.y + depth).contains(&y) =>
                {
                    Some((record, width, width * (height + depth)))
                }
                Shape::Line { .. } | Shape::Point => None,
            })
            .min_by(|a, b| a.2.total_cmp(&b.2));
        // Points come before boxes, so a box repeating the line's own extent never wins.
        let across = |record: &Record| match record.shape {
            Shape::Line { width, .. } => ((record.x - x).max(x - record.x - width).max(0.0), 1),
            Shape::Point => ((record.x - x).abs(), 0),
        };
        // A paragraph's line boxes name the line where it ended; what they hold names its own.
        let best = match around {
            Some((line, width, _)) => (records.iter())
                .filter(|record| !std::ptr::eq(*record, line) && record.y == line.y)
                .filter(|record| (line.x..=line.x + width).contains(&record.x))
                .min_by(|a, b| {
                    let (a, b) = (across(a), across(b));
                    a.0.total_cmp(&b.0).then(a.1.cmp(&b.1))
                })
                .unwrap_or(line),
            None => (records.iter())
                .filter(|record| record.shape == Shape::Point)
                .min_by(|a, b| {
                    let distance =
                        |record: &Record| (record.x - x).powi(2) + (record.y - y).powi(2);
                    distance(a).total_cmp(&distance(b))
                })?,
        };
        let file = (self.inputs.iter()).find(|(tag, _)| *tag == best.input)?;
        Some(Jump::Source {
            file: file.1.clone(),
            at: LineColumn {
                line: (best.line as usize).saturating_sub(1),
                column: 0,
            },
        })
    }

    // `line` counts from zero, as the editor does.
    pub fn place(&self, file: &Path, line: usize) -> Option<Place> {
        let (file, line) = (lexical(file), line as u32 + 1);
        let tags: Vec<u32> = (self.inputs.iter())
            .filter(|(_, input)| matches!(input, SourceFile::Project(path) if *path == file))
            .map(|(tag, _)| *tag)
            .collect();
        let records = || {
            (self.pages.iter().enumerate())
                .flat_map(|(page, records)| records.iter().map(move |record| (page, record)))
                .filter(|(_, record)| tags.contains(&record.input))
        };
        // A line before the first one drawn, such as the preamble, goes to where drawing starts.
        let first = records().next()?;
        let ((page, record), fit) = match (records().find(|(_, record)| record.line == line), first)
        {
            (Some(exact), _) => (exact, Fit::Exact),
            (None, (_, start)) if line < start.line => (first, Fit::Nearest),
            (None, _) => (
                records()
                    .min_by_key(|(_, record)| (record.line.abs_diff(line), record.line < line))?,
                Fit::Nearest,
            ),
        };
        Some(Place {
            at: Spot {
                page: PageIndex(page),
                at: Point::new(record.x, record.y),
            },
            fit,
        })
    }
}
