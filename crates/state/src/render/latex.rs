use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use helix_core::Rope;
use model::latex::fork::{LineMark, PageCount};
use model::latex::sources::{Class, EXTENSION, TexFile, lexical, mains_of, scan, source};
use model::latex::synctex::{Fit, Place, SyncTex};
use model::latex::{BadMain, InstallError, MAGIC_LINES, Magic, Main, Progress, magic};
use model::sheet::Stack;
use model::typeset::{Diagnostic, Origin, PageHash, PagePoint, Warning};
use model::units::Pt;
use reader::pdf::Document;
use slotmap::SecondaryMap;

use crate::job::Job;
use crate::project::files::FileIndex;
use crate::render::pages::{Locating, PagesSeen};
use crate::text::buffer::BufferId;
use crate::view::layout::{Pane, TabPane};
use crate::view::tab::{BesideMut, PagesOf, Showing, ShowingMut, TextTabs};
use crate::{Effect, State};

pub const CLASS_LINES: usize = 50;

pub struct Latex {
    pub tree: TreeState,
    pub mains: SecondaryMap<BufferId, Resolved>,
    pub builds: HashMap<Main, LatexBuild>,
    pub sources: Sources,
}

pub struct Resolved {
    pub version: u64,
    pub sources: u64,
    pub lookup: Lookup,
    pub main: MainOf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    Own,
    Sources,
}

pub struct Sources {
    pub files: Option<HashMap<PathBuf, TexFile>>,
    pub generation: u64,
    pub scan: Scan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    Wanted,
    Running { again: Again },
    Current,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Again {
    No,
    Yes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MainOf {
    Found(Main),
    Unusable(BadMain),
    Ambiguous(Vec<PathBuf>),
    Finding,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeState {
    Unknown,
    Installing(Progress),
    Ready,
    Failed(InstallError),
}

pub struct LatexBuild {
    pub run: BuildRun,
    pub requested: Option<BuildInputs>,
    pub disk: u64,
    pub generation: u64,
    pub newest: Arc<AtomicU64>,
    pub shown: Option<Shown>,
    pub replaced: Vec<PageHash>,
    pub outcome: Outcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildRun {
    Idle,
    Building { generation: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildInputs {
    pub disk: u64,
    pub unsaved: Vec<(BufferId, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Built,
    Failed(Vec<Diagnostic>),
}

pub struct Built {
    pub pdf: Arc<Document>,
    pub pages: Vec<PageHash>,
    pub stack: Stack,
    pub errors: Vec<Diagnostic>,
    pub warnings: Vec<Warning>,
    pub reads: Vec<PathBuf>,
    pub synctex: SyncTex,
}

pub enum Shown {
    Complete(Built),
    Updating {
        edited: Built,
        previous: Option<Built>,
        stack: Stack,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preview {
    Hidden,
    Shown { last: Option<usize> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inputs {
    Requested,
    Changed,
}

pub struct PageSource<'a> {
    pub pdf: &'a Arc<Document>,
    pub index: usize,
    pub hash: PageHash,
}

pub enum Request {
    Build(BuildRequest),
    Forget(Main),
}

pub struct BuildRequest {
    pub main: Main,
    pub generation: u64,
    pub newest: Arc<AtomicU64>,
    pub unsaved: Vec<UnsavedBuffer>,
    pub cursor: Option<LineMark>,
    pub visible: Option<PageCount>,
}

pub struct UnsavedBuffer {
    pub file: PathBuf,
    pub text: Rope,
}

pub enum Done {
    Progress(Progress),
    Installed,
    InstallFailed(InstallError),
    Built {
        main: Main,
        generation: u64,
        step: Step,
    },
}

pub enum Step {
    PagesSoFar(Built),
    PassDone(Built),
    Complete(Built),
    Failed(Vec<Diagnostic>),
    Superseded,
}

impl Latex {
    pub fn new() -> Latex {
        Latex {
            tree: TreeState::Unknown,
            mains: SecondaryMap::new(),
            builds: HashMap::new(),
            sources: Sources {
                files: None,
                generation: 0,
                scan: Scan::Wanted,
            },
        }
    }

    pub fn main_of(&self, buffer: BufferId) -> Option<&Main> {
        match &self.mains.get(buffer)?.main {
            MainOf::Found(main) => Some(main),
            MainOf::Unusable(_) | MainOf::Ambiguous(_) | MainOf::Finding | MainOf::Unknown => None,
        }
    }

    pub fn build_of(&self, buffer: BufferId) -> Option<&LatexBuild> {
        self.builds.get(self.main_of(buffer)?)
    }

    pub fn stack(&self, buffer: BufferId) -> Option<&Stack> {
        Some(self.build_of(buffer)?.shown.as_ref()?.stack())
    }

    pub fn changed(&mut self, paths: &[PathBuf]) {
        let touched = (paths.iter()).find(|path| {
            path.extension()
                .is_some_and(|extension| extension == EXTENSION)
        });
        self.sources.scan = match (touched, self.sources.scan) {
            (Some(_), Scan::Current) => Scan::Wanted,
            (Some(_), Scan::Running { .. }) => Scan::Running { again: Again::Yes },
            (Some(_), Scan::Wanted) | (None, _) => self.sources.scan,
        };
        for (main, build) in self.builds.iter_mut() {
            let reads = (build.shown.iter()).flat_map(|shown| &shown.latest().reads);
            let read = (reads.map(PathBuf::as_path))
                .chain(std::iter::once(main.file()))
                .any(|read| paths.iter().any(|path| path == read));
            match read {
                true => build.disk += 1,
                false => {}
            }
        }
    }
}

impl LatexBuild {
    pub fn new() -> LatexBuild {
        LatexBuild {
            run: BuildRun::Idle,
            requested: None,
            disk: 0,
            generation: 0,
            newest: Arc::new(AtomicU64::new(0)),
            shown: None,
            replaced: Vec::new(),
            outcome: Outcome::Pending,
        }
    }

    pub fn show(&mut self, shown: Shown) {
        self.replaced = (self.shown.as_ref()).map_or_else(Vec::new, Shown::pages);
        self.shown = Some(shown);
    }
}

impl Built {
    pub fn page(&self, index: usize) -> Option<PageSource<'_>> {
        Some(PageSource {
            pdf: &self.pdf,
            index,
            hash: *self.pages.get(index)?,
        })
    }
}

impl Shown {
    pub fn updating(edited: Built, before: Option<Shown>) -> Shown {
        let previous = match before {
            Some(Shown::Complete(built)) => Some(built),
            Some(Shown::Updating { previous, .. }) => previous,
            None => None,
        };
        let sizes = (edited.stack.sizes().iter().copied())
            .chain((previous.iter()).flat_map(|previous| {
                previous
                    .stack
                    .sizes()
                    .iter()
                    .copied()
                    .skip(edited.pages.len())
            }))
            .collect();
        let stack = Stack::new(sizes).unwrap_or_else(|| edited.stack.clone());
        Shown::Updating {
            edited,
            previous,
            stack,
        }
    }

    pub fn stack(&self) -> &Stack {
        match self {
            Shown::Complete(built) => &built.stack,
            Shown::Updating { stack, .. } => stack,
        }
    }

    pub fn latest(&self) -> &Built {
        match self {
            Shown::Complete(built) | Shown::Updating { edited: built, .. } => built,
        }
    }

    pub fn builds(&self) -> impl Iterator<Item = &Built> {
        let (newest, older) = match self {
            Shown::Complete(built) => (built, None),
            Shown::Updating {
                edited, previous, ..
            } => (edited, previous.as_ref()),
        };
        std::iter::once(newest).chain(older)
    }

    pub fn built(&self, index: usize) -> Option<&Built> {
        self.builds().find(|built| index < built.pages.len())
    }

    pub fn page(&self, index: usize) -> Option<PageSource<'_>> {
        self.built(index)?.page(index)
    }

    pub fn place(&self, file: &Path, line: u32) -> Option<Place> {
        let mut places = (self.builds()).filter_map(|built| built.synctex.place(file, line));
        let newest = places.next()?;
        match newest.fit {
            Fit::Exact => Some(newest),
            Fit::Nearest => Some((places.find(|place| place.fit == Fit::Exact)).unwrap_or(newest)),
        }
    }

    pub fn pages(&self) -> Vec<PageHash> {
        (0..self.stack().sizes().len())
            .filter_map(|index| self.page(index).map(|page| page.hash))
            .collect()
    }
}

pub fn sync(state: &mut State, out: &mut Vec<Effect>) {
    let State {
        layout,
        buffers,
        project,
        latex,
        ..
    } = state;
    let open: HashSet<BufferId> = (layout.panes().values())
        .flat_map(Pane::items)
        .filter_map(|item| match item.tab.as_text()? {
            TextTabs::Typeset(PagesOf::Latex, tab) => Some(tab.text.buffer()),
            TextTabs::Typeset(PagesOf::Typst, _) | TextTabs::Code(_) | TextTabs::Markdown(_) => {
                None
            }
        })
        .collect();
    latex.mains.retain(|buffer, _| open.contains(&buffer));
    let shown: Vec<(BufferId, Option<usize>)> = (layout.panes().values())
        .filter_map(|pane| match pane.active_text()?.showing() {
            Showing::Pages(text, pages, _, PagesOf::Latex) => {
                let stack = latex.stack(text.buffer());
                let last = match (stack, pages.last) {
                    (Some(stack), Some(measure)) => {
                        Some(pages.view.frame(stack, measure.viewport).pages.end)
                    }
                    (Some(_) | None, _) => None,
                };
                Some((text.buffer(), last))
            }
            Showing::Pages(_, _, _, PagesOf::Typst)
            | Showing::Source(_)
            | Showing::Diff(..)
            | Showing::Document(..) => None,
        })
        .collect();
    for &(buffer, _) in &shown {
        let Some(entry) = buffers.get(buffer) else {
            continue;
        };
        let current = (entry.doc.version, latex.sources.generation);
        match latex.mains.get(buffer) {
            Some(resolved) if (resolved.version, resolved.sources) == current => continue,
            Some(_) | None => {}
        }
        let dir = entry.path.parent().unwrap_or(project.root.path());
        let head: String = (entry.doc.text.lines().take(CLASS_LINES))
            .map(std::borrow::Cow::<str>::from)
            .collect();
        let named = (head.lines().take(MAGIC_LINES)).find_map(|line| match magic(line) {
            Some(Magic::Root(root)) => Some(lexical(&dir.join(root))),
            Some(Magic::Program(_) | Magic::UnknownProgram(_)) | None => None,
        });
        let found = |file: PathBuf| match Main::of(file) {
            Ok(main) => MainOf::Found(main),
            Err(bad) => MainOf::Unusable(bad),
        };
        let (lookup, main) = match (named, scan(&head).class) {
            (Some(file), _) => (Lookup::Own, found(file)),
            (None, Class::Main) => (Lookup::Own, found(entry.path.clone())),
            (None, Class::Subfile { main }) => {
                let named = source(dir, &main, Path::is_file);
                let main = match named {
                    Some(file) => found(file),
                    None => MainOf::Unusable(BadMain::Missing {
                        file: lexical(&dir.join(&main)),
                    }),
                };
                (Lookup::Own, main)
            }
            (None, Class::Part) => {
                let main = match &latex.sources.files {
                    None => MainOf::Finding,
                    Some(files) => {
                        let mains = mains_of(&entry.path, files);
                        match mains.as_slice() {
                            [] => MainOf::Unknown,
                            [main] => found(main.clone()),
                            [_, _, ..] => MainOf::Ambiguous(mains),
                        }
                    }
                };
                (Lookup::Sources, main)
            }
        };
        latex.mains.insert(
            buffer,
            Resolved {
                version: current.0,
                sources: current.1,
                lookup,
                main,
            },
        );
    }
    let looking = (latex.mains.values()).find(|resolved| resolved.lookup == Lookup::Sources);
    match (&latex.sources.scan, looking, &project.index) {
        (Scan::Wanted, Some(_), FileIndex::Ready(indexed)) => {
            let files = (indexed.files.iter())
                .filter(|file| file.as_str().ends_with(".tex"))
                .cloned()
                .collect();
            latex.sources.scan = Scan::Running { again: Again::No };
            out.push(Effect::Job(Job::TexSources {
                root: project.root.path().to_owned(),
                files,
            }));
        }
        _ => {}
    }
    let Latex { mains, builds, .. } = latex;
    let main_of = |buffer: BufferId| match &mains.get(buffer)?.main {
        MainOf::Found(main) => Some(main),
        MainOf::Unusable(_) | MainOf::Ambiguous(_) | MainOf::Finding | MainOf::Unknown => None,
    };
    let projects: HashSet<&Main> = mains.keys().filter_map(main_of).collect();
    let visible: Vec<(&Main, Option<usize>)> = (shown.iter())
        .filter_map(|&(buffer, last)| Some((main_of(buffer)?, last)))
        .collect();
    let focused = (layout.focused().active_text()).map(|tab| tab.text());
    let closed: Vec<Main> = (builds.iter())
        .filter(|(main, build)| !projects.contains(main) && build.run == BuildRun::Idle)
        .map(|(main, _)| main.clone())
        .collect();
    for main in closed {
        builds.remove(&main);
        out.push(Effect::Latex(Request::Forget(main)));
    }
    let opened: Vec<Main> = (projects.iter())
        .filter(|main| !builds.contains_key(**main))
        .map(|main| (*main).clone())
        .collect();
    for main in opened {
        builds.insert(main, LatexBuild::new());
    }
    for (main, build) in builds
        .iter_mut()
        .filter(|(main, _)| projects.contains(main))
    {
        let under_root = |path: &std::path::Path| path.starts_with(main.root());
        let mut unsaved: Vec<(BufferId, u64)> = (buffers.iter())
            .filter(|(_, buffer)| under_root(&buffer.path) && buffer.doc.is_modified())
            .map(|(id, buffer)| (id, buffer.doc.version))
            .collect();
        unsaved.sort_unstable();
        let inputs = BuildInputs {
            disk: build.disk,
            unsaved,
        };
        let previews: Vec<Option<usize>> = (visible.iter())
            .filter(|(shown, _)| *shown == main)
            .map(|(_, last)| *last)
            .collect();
        let preview = match previews.as_slice() {
            [] => Preview::Hidden,
            lasts => Preview::Shown {
                last: lasts.iter().flatten().max().copied(),
            },
        };
        let changed = match &build.requested {
            Some(requested) if *requested == inputs => Inputs::Requested,
            Some(_) | None => Inputs::Changed,
        };
        match (preview, build.run, changed) {
            (Preview::Hidden, _, _) | (Preview::Shown { .. }, _, Inputs::Requested) => {}
            (Preview::Shown { .. }, BuildRun::Building { generation, .. }, Inputs::Changed) => {
                build.newest.store(generation + 1, Ordering::Relaxed);
            }
            (Preview::Shown { last }, BuildRun::Idle, Inputs::Changed) => {
                build.generation += 1;
                build.newest.store(build.generation, Ordering::Relaxed);
                build.run = BuildRun::Building {
                    generation: build.generation,
                };
                let cursor = focused
                    .map(|text| (text, &buffers[text.buffer()]))
                    .filter(|(_, buffer)| under_root(&buffer.path))
                    .map(|(text, buffer)| {
                        let rope = buffer.doc.text.slice(..);
                        LineMark {
                            file: buffer.path.clone(),
                            line: rope.char_to_line(text.selection.primary().cursor(rope)) as u32
                                + 1,
                        }
                    });
                let unsaved = (inputs.unsaved.iter())
                    .map(|(id, _)| UnsavedBuffer {
                        file: buffers[*id].path.clone(),
                        text: buffers[*id].doc.text.clone(),
                    })
                    .collect();
                build.requested = Some(inputs);
                out.push(Effect::Latex(Request::Build(BuildRequest {
                    main: main.clone(),
                    generation: build.generation,
                    newest: build.newest.clone(),
                    unsaved,
                    cursor,
                    visible: last.map(|last| PageCount(last as u32)),
                })));
            }
        }
    }
    for pane in layout.panes_mut().map(|(_, pane)| pane) {
        let Some(ShowingMut::Pages(text, view, beside, PagesOf::Latex)) =
            pane.active_text_mut().map(TextTabs::showing_mut)
        else {
            continue;
        };
        let Some(shown) = latex
            .build_of(text.buffer())
            .and_then(|build| build.shown.as_ref())
        else {
            continue;
        };
        let buffer = &buffers[text.buffer()];
        let rope = buffer.doc.text.slice(..);
        let cursor = rope.char_to_line(text.selection.primary().cursor(rope));
        // Beside the source the pages follow its cursor once per line it moves to.
        let line = match (view.locating, beside) {
            (Locating::Line(line), _) => line,
            (Locating::Settled, BesideMut::Source(Some(seen), _)) if seen.cursor == cursor => {
                continue;
            }
            (Locating::Settled, BesideMut::Source(seen, _)) => {
                *seen = Some(PagesSeen { cursor });
                cursor
            }
            (Locating::Settled, BesideMut::Alone) => continue,
        };
        match shown.place(&buffer.path, line as u32 + 1) {
            Some(place) => view.show(PagePoint {
                page: place.page,
                x: Pt(place.x),
                y: Pt(place.y),
            }),
            None => view.locating = Locating::Settled,
        }
    }
}

pub fn scanned(state: &mut State, files: Vec<(PathBuf, TexFile)>) {
    let sources = &mut state.latex.sources;
    sources.files = Some(files.into_iter().collect());
    sources.generation += 1;
    sources.scan = match sources.scan {
        Scan::Running { again: Again::Yes } => Scan::Wanted,
        Scan::Running { again: Again::No } | Scan::Wanted | Scan::Current => Scan::Current,
    };
}

pub fn finish(state: &mut State, done: Done) {
    let _span = tracing::trace_span!("latex finish").entered();
    let latex = &mut state.latex;
    match done {
        Done::Progress(progress) => latex.tree = TreeState::Installing(progress),
        Done::Installed => latex.tree = TreeState::Ready,
        Done::InstallFailed(error) => latex.tree = TreeState::Failed(error),
        Done::Built {
            main,
            generation,
            step,
        } => {
            let Some(build) = latex.builds.get_mut(&main) else {
                return;
            };
            match build.run {
                BuildRun::Building {
                    generation: running,
                    ..
                } if running == generation => {}
                BuildRun::Building { .. } | BuildRun::Idle => return,
            }
            match step {
                Step::PagesSoFar(built) => {
                    let before = build.shown.take();
                    build.replaced = before.as_ref().map_or_else(Vec::new, Shown::pages);
                    build.shown = Some(Shown::updating(built, before));
                }
                Step::PassDone(built) => {
                    build.show(Shown::Complete(built));
                    build.outcome = Outcome::Built;
                }
                Step::Complete(built) => {
                    build.show(Shown::Complete(built));
                    build.outcome = Outcome::Built;
                    build.run = BuildRun::Idle;
                }
                Step::Failed(errors) => {
                    build.outcome = match errors.is_empty() {
                        true => Outcome::Failed(vec![Diagnostic {
                            origin: Origin::Detached,
                            message: "the build failed without a message".into(),
                            hints: Vec::new(),
                        }]),
                        false => Outcome::Failed(errors),
                    };
                    build.run = BuildRun::Idle;
                }
                Step::Superseded => build.run = BuildRun::Idle,
            }
        }
    }
}

#[cfg(feature = "typeset")]
pub use runtime::{LatexRuntime, Settings, run};

#[cfg(feature = "typeset")]
mod runtime {
    use std::collections::HashMap;
    use std::hash::Hasher as _;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

    use model::latex::{Engine, Main, Mirror};
    use model::typeset::{Diagnostic, Origin};
    use reader::pdf::Document;
    use siphasher::sip::SipHasher13;
    use typeset::latex::build::{
        self, BuildEvent, EngineSession, Job, Outcome, Output, UnsavedText,
    };
    use typeset::latex::fork::{BuildFolder, Still, TexforkLibrary};
    use typeset::latex::programs::{Programs, Source};
    use typeset::latex::tree::{ProvideError, Tree};

    use super::{Built, Done, Request, Step};

    pub const INSTALL_ROUNDS: usize = 8;

    pub struct Settings {
        pub tree_dir: PathBuf,
        pub builds: BuildFolder,
        pub mirror: Mirror,
        pub default: Engine,
        pub source: Source,
        pub library: TexforkLibrary,
    }

    pub struct LatexRuntime {
        pub settings: Settings,
        tree: RwLock<TreeSlot>, // private: builds hold it for reading for their whole run, so an install waits for them and no build starts during one.
        sessions: Mutex<HashMap<Main, EngineSession>>, // private: a build takes its project's session out and puts it back. State runs one build per project, so the two never race.
    }

    enum TreeSlot {
        Absent,
        Ready { tree: Tree, programs: Programs },
    }

    impl LatexRuntime {
        pub fn new(settings: Settings) -> LatexRuntime {
            LatexRuntime {
                settings,
                tree: RwLock::new(TreeSlot::Absent),
                sessions: Mutex::new(HashMap::new()),
            }
        }

        fn sessions(&self) -> MutexGuard<'_, HashMap<Main, EngineSession>> {
            self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    pub fn run(runtime: &LatexRuntime, request: Request, send: &dyn Fn(Done) -> bool) {
        match request {
            Request::Forget(main) => {
                let forgotten = runtime.sessions().remove(&main);
                drop(forgotten);
            }
            Request::Build(request) => {
                let step = {
                    let file = request.main.file().display();
                    let _span = tracing::info_span!("latex build request", main = %file).entered();
                    let fail = |message: String| {
                        Step::Failed(vec![Diagnostic {
                            origin: Origin::Detached,
                            message,
                            hints: Vec::new(),
                        }])
                    };
                    let settings = &runtime.settings;
                    let mut hasher = SipHasher13::new();
                    hasher.write(request.main.file().as_os_str().as_encoded_bytes());
                    let job = Job {
                        main: request.main.clone(),
                        default: settings.default,
                        out: settings.builds.child(&format!("{:016x}", hasher.finish())),
                        unsaved: (request.unsaved.iter())
                            .map(|buffer| UnsavedText {
                                file: buffer.file.clone(),
                                text: buffer.text.to_string(),
                            })
                            .collect(),
                        cursor: request.cursor.clone(),
                        visible: request.visible,
                    };
                    let mut session = runtime.sessions().remove(&request.main);
                    let mut still = || match request.newest.load(Ordering::Relaxed) {
                        newest if newest == request.generation => Still::Wanted,
                        _ => Still::Superseded,
                    };
                    let mut progress = |step| {
                        send(Done::Progress(step));
                    };
                    let unusable =
                        || fail("the TeX tree is unusable after a failed install".into());
                    let mut rounds = 0;
                    let step = loop {
                        let slot = match runtime.tree.read() {
                            Ok(slot) => slot,
                            Err(_) => break unusable(),
                        };
                        let (tree, programs) = match &*slot {
                            TreeSlot::Ready { tree, programs } => (tree, programs),
                            TreeSlot::Absent => {
                                drop(slot);
                                let mut slot = match runtime.tree.write() {
                                    Ok(slot) => slot,
                                    Err(_) => break unusable(),
                                };
                                match &*slot {
                                    TreeSlot::Ready { .. } => {}
                                    TreeSlot::Absent => {
                                        match Tree::ready(
                                            settings.tree_dir.clone(),
                                            &settings.mirror,
                                            &settings.source,
                                            &mut progress,
                                        ) {
                                            Ok((tree, programs)) => {
                                                *slot = TreeSlot::Ready { tree, programs };
                                                send(Done::Installed);
                                            }
                                            Err(error) => {
                                                send(Done::InstallFailed(error.clone()));
                                                break fail(format!(
                                                    "installing TeX Live: {error}"
                                                ));
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                        };
                        let mut events = |event: BuildEvent| {
                            let step = match event {
                                BuildEvent::PagesSoFar(output) => {
                                    built(output).map(Step::PagesSoFar)
                                }
                                BuildEvent::PassDone(output) => built(output).map(Step::PassDone),
                            };
                            match step {
                                Ok(step) => {
                                    send(Done::Built {
                                        main: request.main.clone(),
                                        generation: request.generation,
                                        step,
                                    });
                                }
                                Err(error) => tracing::warn!(%error, "reading a LaTeX PDF"),
                            }
                        };
                        let outcome = build::build(
                            tree,
                            programs,
                            &settings.library.path,
                            &mut session,
                            &job,
                            &mut still,
                            &mut events,
                        );
                        match outcome {
                            Ok(Outcome::Built(output)) => {
                                break match built(output) {
                                    Ok(built) => Step::Complete(built),
                                    Err(error) => fail(format!("reading the built PDF: {error}")),
                                };
                            }
                            Ok(Outcome::Failed(report)) => {
                                break match report.errors.is_empty() {
                                    true => fail("the build produced no PDF".into()),
                                    false => Step::Failed(report.errors),
                                };
                            }
                            Ok(Outcome::Superseded) => break Step::Superseded,
                            Err(error) => break fail(error.to_string()),
                            Ok(Outcome::Missing(wanted)) => {
                                drop(slot);
                                rounds += 1;
                                match rounds {
                                    rounds if rounds > INSTALL_ROUNDS => {
                                        break fail(format!(
                                            "still missing files after {INSTALL_ROUNDS} installs"
                                        ));
                                    }
                                    _ => {}
                                }
                                let mut slot = match runtime.tree.write() {
                                    Ok(slot) => slot,
                                    Err(_) => break unusable(),
                                };
                                let (tree, programs) = match &mut *slot {
                                    TreeSlot::Ready { tree, programs } => (tree, programs),
                                    TreeSlot::Absent => continue,
                                };
                                match tree.provide(
                                    &wanted,
                                    programs,
                                    settings.source.binaries(),
                                    &mut progress,
                                ) {
                                    Ok(_) => {
                                        send(Done::Installed);
                                    }
                                    Err(error) => {
                                        match &error {
                                            ProvideError::Install { error, .. } => {
                                                send(Done::InstallFailed(error.clone()));
                                            }
                                            ProvideError::NoProvider(_)
                                            | ProvideError::StillMissing(_) => {}
                                        }
                                        break fail(error.to_string());
                                    }
                                }
                            }
                        }
                    };
                    match session {
                        Some(session) => {
                            runtime.sessions().insert(request.main.clone(), session);
                        }
                        None => {}
                    }
                    step
                };
                send(Done::Built {
                    main: request.main,
                    generation: request.generation,
                    step,
                });
            }
        }
    }

    fn built(output: Output) -> Result<Built, reader::pdf::PdfError> {
        let document = Document::open(Arc::from(output.pdf))?;
        Ok(Built {
            pages: document.page_hashes(),
            stack: document.pages.clone(),
            pdf: Arc::new(document),
            errors: output.errors,
            warnings: output.warnings,
            reads: output.reads,
            synctex: output.synctex,
        })
    }
}
