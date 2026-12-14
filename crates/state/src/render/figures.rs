use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use model::color::{Palette, Rgb};
use model::typeset::Svg;
use model::units::Pt;

use crate::Effect;
use crate::book::BookFiles;
use crate::job::Job;
use crate::json_canvas::{JsonCanvasFile, JsonCanvasFiles};
use crate::render::document::Documents;
use crate::render::flow;
use crate::render::markdown::{
    Block, BlockKind, Figure, Image, ImageFile, LocalImage, OwnBlock, SpanKind,
};
use crate::render::typst::Request;
use crate::viewer::{ProbeError, Probed};

/// Unreferenced figures kept for undo and reopened views; older ones are evicted.
pub const SPARE: usize = 64;

/// How figures are drawn; a change drops every cached figure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub text: Rgb,
    /// Size of the prose figures sit in; the typesetter matches math to its x-height.
    pub prose_size: Pt,
    pub palette: Palette,
}

/// What documents show that is made off the UI thread: figures typeset by content in one look,
/// and the sizes of image files.
pub struct Figures {
    pub look: Look,
    pub entries: HashMap<Figure, Entry<Render>>,
    pub images: HashMap<LocalImage, Entry<Probe>>,
    /// Bumped when an entry fills; eviction leaves it, as no parse references an evicted entry.
    pub generation: u64,
    /// Bumped by every reference walk; entries seen by the latest walk are live.
    pub clock: u64,
}

pub struct Entry<R> {
    pub render: R,
    /// `Figures::clock` of the last walk that found the entry in a parsed document.
    pub used: u64,
    /// `Figures::generation` when the render arrived; 0 while pending.
    pub filled: u64,
}

#[derive(Clone, Debug)]
pub enum Render {
    Pending,
    Ready(Svg),
    Failed(Arc<str>),
}

#[derive(Clone, Debug)]
pub enum Probe {
    Pending,
    Read(Probed),
    Failed(Arc<str>),
}

impl Figures {
    pub fn new(look: Look) -> Figures {
        Figures {
            look,
            entries: HashMap::new(),
            images: HashMap::new(),
            generation: 0,
            clock: 0,
        }
    }

    pub fn get(&self, figure: Figure) -> Option<&Render> {
        self.entries.get(&figure).map(|entry| &entry.render)
    }

    pub fn image(&self, image: &LocalImage) -> Option<&Probe> {
        self.images.get(image).map(|entry| &entry.render)
    }
}

pub fn each_figure<O: flow::Origin>(blocks: &[Block<O>], mut f: impl FnMut(Figure, &str)) {
    for block in blocks {
        match &block.kind {
            BlockKind::Own(own) => match own.figure() {
                Some((figure, text)) => f(figure, text),
                None => {}
            },
            _ => match block.inline() {
                Some(inline) => {
                    for span in inline.spans.iter() {
                        match span.kind {
                            SpanKind::Math(figure) => f(figure, &inline.text[span.range.clone()]),
                            SpanKind::Text
                            | SpanKind::Code
                            | SpanKind::Html
                            | SpanKind::Footnote
                            | SpanKind::Image => {}
                        }
                    }
                }
                None => {}
            },
        }
    }
}

/// Each image file shown on its own in `blocks`.
pub fn each_image<O: flow::Origin>(blocks: &[Block<O>], mut f: impl FnMut(&LocalImage)) {
    for block in blocks {
        match &block.kind {
            BlockKind::Image(Image {
                file: ImageFile::Local(local),
                ..
            }) => f(local),
            BlockKind::Own(own) => match own.image() {
                Some(local) => f(local),
                None => {}
            },
            _ => {}
        }
    }
}

/// Requests new figures and image sizes, and evicts the oldest unreferenced beyond `SPARE`.
pub fn mark(
    figures: &mut Figures,
    documents: &Documents,
    books: &BookFiles,
    json_canvases: &JsonCanvasFiles,
    out: &mut Vec<Effect>,
) {
    figures.clock += 1;
    let Figures {
        look,
        entries,
        images,
        clock,
        ..
    } = figures;
    for book in books.values() {
        each_image(&book.flow.flow.blocks, |local| {
            match images.get_mut(local) {
                Some(entry) => entry.used = *clock,
                None => {
                    let entry = Entry {
                        render: Probe::Pending,
                        used: *clock,
                        filled: 0,
                    };
                    images.insert(local.clone(), entry);
                    out.push(Effect::Job(Job::Probe(local.clone())));
                }
            }
        });
    }
    let cards = json_canvases.values().flat_map(JsonCanvasFile::cards);
    for markdown in documents
        .values()
        .map(|parsed| &parsed.markdown)
        .chain(cards)
    {
        each_figure(&markdown.blocks, |figure, source| {
            match entries.get_mut(&figure) {
                Some(entry) => entry.used = *clock,
                None => {
                    let entry = Entry {
                        render: Render::Pending,
                        used: *clock,
                        filled: 0,
                    };
                    entries.insert(figure, entry);
                    out.push(Effect::Typeset(Request::Figure {
                        figure,
                        look: *look,
                        source: Arc::from(source),
                    }));
                }
            }
        });
        each_image(&markdown.blocks, |local| match images.get_mut(local) {
            Some(entry) => entry.used = *clock,
            None => {
                let entry = Entry {
                    render: Probe::Pending,
                    used: *clock,
                    filled: 0,
                };
                images.insert(local.clone(), entry);
                out.push(Effect::Job(Job::Probe(local.clone())));
            }
        });
    }
    evict(entries, *clock);
    evict(images, *clock);
}

/// Drops the oldest entries the walk at `clock` didn't reach, keeping `SPARE` of them.
fn evict<K, R>(entries: &mut HashMap<K, Entry<R>>, clock: u64) {
    let unreferenced = entries.values().filter(|entry| entry.used != clock).count();
    match unreferenced > SPARE {
        false => {}
        true => {
            let mut ages: Vec<u64> = (entries.values())
                .filter(|entry| entry.used != clock)
                .map(|entry| entry.used)
                .collect();
            let cut = unreferenced - SPARE;
            ages.select_nth_unstable(cut - 1);
            let oldest = ages[cut - 1];
            let mut evict = cut;
            entries.retain(|_, entry| match (entry.used <= oldest, evict) {
                (true, 1..) => {
                    evict -= 1;
                    false
                }
                (true, 0) | (false, _) => true,
            });
        }
    }
}

/// Takes an image's size; a size for an image no longer shown is dropped.
pub fn settle(figures: &mut Figures, images: Vec<(LocalImage, Probe)>) {
    figures.generation += 1;
    for (image, render) in images {
        let entry = Entry {
            render,
            used: figures.clock,
            filled: figures.generation,
        };
        figures.images.insert(image, entry);
    }
}

pub fn probed(figures: &mut Figures, image: LocalImage, result: Result<Probed, ProbeError>) {
    match figures.images.get_mut(&image) {
        Some(
            entry @ Entry {
                render: Probe::Pending,
                ..
            },
        ) => {
            entry.render = match result {
                Ok(probed) => Probe::Read(probed),
                Err(error) => {
                    tracing::debug!(place = ?image.place, %error, "image size unreadable");
                    Probe::Failed(Arc::from(error.to_string()))
                }
            };
            figures.generation += 1;
            entry.filled = figures.generation;
        }
        Some(_) | None => {}
    }
}

/// Reads again the size of each shown image among `paths`.
pub fn reprobe(figures: &mut Figures, paths: &[PathBuf], out: &mut Vec<Effect>) {
    let changed = |(image, _): &(&LocalImage, &mut Entry<Probe>)| {
        paths.iter().any(|path| path == image.place.file())
    };
    for (image, entry) in figures.images.iter_mut().filter(changed) {
        entry.render = Probe::Pending;
        out.push(Effect::Job(Job::Probe(image.clone())));
    }
}

// A typeset figure fills its entry, unless the look changed or it was filled meanwhile.
pub fn filled(figures: &mut Figures, figure: Figure, look: Look, result: Result<Svg, String>) {
    match (look == figures.look, figures.entries.get_mut(&figure)) {
        (
            true,
            Some(
                entry @ Entry {
                    render: Render::Pending,
                    ..
                },
            ),
        ) => {
            entry.render = match result {
                Ok(svg) => Render::Ready(svg),
                Err(error) => {
                    tracing::debug!(?figure, %error, "figure failed");
                    Render::Failed(Arc::from(error))
                }
            };
            figures.generation += 1;
            entry.filled = figures.generation;
        }
        (true, Some(_) | None) | (false, _) => {}
    }
}
