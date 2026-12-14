// Shared by the unit and integration suites; each uses a subset.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use model::color::{Palette, Rgb};
use model::command::Shown;
use model::config::TabsConfig;
use model::key::{Key, KeyCode, Mods};
use model::register::Clipboard;
use state::file::OpenFile;
use state::text::buffer::{BufferId, TextDoc};
use state::view::layout::TabPane;

use state::project::watch::{self, Watcher};
use state::render::figures::Look;
use state::render::typst::Request;
use state::view::layout::PaneId;
use state::view::tab::Tab;
use state::view::text_view::TextView;
use state::{Confirm, Effect, Overlay, Root, State, input, job, text::registers};

pub struct Harness {
    pub state: State,
    pub quit: bool,
    /// Stands in for the host clipboards: `[system, primary]`.
    pub clipboard: [Option<String>; 2],
    /// URLs the host was asked to open, in order.
    pub urls: Vec<String>,
    pub latex: Vec<state::render::latex::Request>,
    pub typesetting: Typesetting,
    /// Typeset requests waiting for `release`.
    pub held: Vec<Request>,
    effects: Vec<Effect>,
    watcher: Option<(Watcher, mpsc::Receiver<Vec<PathBuf>>)>,
    _dir: Option<tempfile::TempDir>,
}

/// Light text on a base16 palette, for figures typeset in tests.
pub const LOOK: Look = Look {
    text: Rgb {
        r: 0xd0,
        g: 0xd0,
        b: 0xd0,
    },
    prose_size: model::units::Pt(12.0),
    palette: Palette(
        [Rgb {
            r: 0x80,
            g: 0x80,
            b: 0x80,
        }; 16],
    ),
};

/// Typesets on one process-wide typesetter with the embedded fonts, so results do not depend
/// on the machine.
#[cfg(feature = "integration")]
fn run_typeset(request: Request) -> state::render::typst::Done {
    use std::sync::{Mutex, OnceLock};
    static TYPESETTER: OnceLock<Mutex<(typeset::Typesetter, String)>> = OnceLock::new();
    let mut guard = TYPESETTER
        .get_or_init(|| {
            Mutex::new((
                typeset::Typesetter::new(typeset::FontSource::Embedded, "Libertinus Serif")
                    .expect("embedded math font"),
                String::new(),
            ))
        })
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (typesetter, text) = &mut *guard;
    state::render::typst::run(typesetter, request, text)
}

/// Whether typeset requests run as they arrive or wait in `Harness::held`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Typesetting {
    Run,
    Hold,
}

fn slot(clipboard: Clipboard) -> usize {
    match clipboard {
        Clipboard::System => 0,
        Clipboard::Primary => 1,
    }
}

pub fn canonical(dir: &std::path::Path, rel: &str) -> std::path::PathBuf {
    dir.canonicalize().unwrap().join(rel)
}

pub fn hunk(before: std::ops::Range<u32>, after: std::ops::Range<u32>) -> state::git::diff::Hunk {
    state::git::diff::Hunk { before, after }
}

impl Harness {
    pub fn cursor_line(&self) -> usize {
        let text = self.doc().text.slice(..);
        self.view().selection.primary().cursor_line(text)
    }

    fn boot(root: &Path, watcher: Option<(Watcher, mpsc::Receiver<Vec<PathBuf>>)>) -> Harness {
        let root = Root::open(root).expect("temp dir is a directory");
        let state = State::new(
            root,
            helix_core::config::default_lang_loader(),
            TabsConfig::default(),
            LOOK,
        )
        .expect("keymap builds");
        let mut harness = Harness {
            state,
            quit: false,
            clipboard: [None, None],
            urls: Vec::new(),
            latex: Vec::new(),
            typesetting: Typesetting::Run,
            held: Vec::new(),
            effects: Vec::new(),
            watcher,
            _dir: None,
        };
        state::boot(&mut harness.state, &mut harness.effects);
        harness.drain();
        harness
    }

    /// Runs a state operation that may queue effects, then drains them.
    pub fn run<R>(&mut self, f: impl FnOnce(&mut State, &mut Vec<Effect>) -> R) -> R {
        let result = f(&mut self.state, &mut self.effects);
        self.drain();
        result
    }

    /// Boots like the host does: index, root listing and git status run to completion.
    pub fn new(root: &Path) -> Harness {
        Harness::boot(root, None)
    }

    /// Like `new`, but with a live file watcher whose events `wait_for_events` delivers.
    pub fn watched(root: &Path) -> Harness {
        let (tx, rx) = mpsc::channel();
        let watcher = watch::start(move |paths| {
            let _ = tx.send(paths);
        })
        .expect("watcher starts");
        Harness::boot(root, Some((watcher, rx)))
    }

    /// Opens `name` in a fresh temp dir holding `marked` (helix `#[|]#` notation) and applies its selection.
    pub fn with(name: &str, marked: &str) -> Harness {
        let dir = tempfile::tempdir().expect("temp dir");
        let (text, selection) = helix_core::test::print(marked);
        std::fs::write(dir.path().join(name), text).expect("write fixture");
        let mut harness = Harness::new(dir.path());
        harness.keys(&format!(":o {name}<ret>"));
        harness.view_mut().selection = selection;
        harness._dir = Some(dir);
        harness
    }

    /// Types keys in helix notation: plain chars, `<esc>`, `<ret>`, `<C-x>`, `<A-x>`, `<S-tab>`.
    pub fn keys(&mut self, keys: &str) {
        let mut rest = keys;
        while let Some(c) = rest.chars().next() {
            let (key, len) = match (c, rest.find('>')) {
                ('<', Some(end)) if end > 1 => (special(&rest[1..end]), end + 1),
                _ => (Key::char(c), c.len_utf8()),
            };
            rest = &rest[len..];
            input::key(&mut self.state, key, &mut self.effects);
            self.drain();
        }
    }

    /// Feeds changed paths as the watcher would.
    pub fn changed(&mut self, paths: Vec<PathBuf>) {
        watch::changed(&mut self.state, paths, &mut self.effects);
        self.drain();
    }

    /// Delivers watcher batches until `done` holds or the timeout passes.
    pub fn wait_for_events(&mut self, done: impl Fn(&State) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match done(&self.state) {
                true => return true,
                false => {}
            }
            let batch = match &self.watcher {
                Some((_, rx)) => rx.recv_timeout(Duration::from_millis(50)),
                None => panic!("harness has no watcher"),
            };
            match batch {
                Ok(paths) => self.changed(paths),
                Err(_) => {}
            }
        }
        done(&self.state)
    }

    /// True when any watcher batch arrives within half a second.
    pub fn events_arrive(&mut self) -> bool {
        match &self.watcher {
            Some((_, rx)) => rx.recv_timeout(Duration::from_millis(500)).is_ok(),
            None => panic!("harness has no watcher"),
        }
    }

    /// Runs a typeset request as the host's typeset thread would; without the typesetter
    /// (unit tests) it is held.
    fn typeset(&mut self, request: Request) {
        #[cfg(feature = "integration")]
        {
            let done = run_typeset(request);
            job::complete(
                &mut self.state,
                job::JobResult::Typeset(done),
                &mut self.effects,
            );
        }
        #[cfg(not(feature = "integration"))]
        self.held.push(request);
    }

    /// Runs held typeset request `index`, then what it queued.
    pub fn release(&mut self, index: usize) {
        let request = self.held.remove(index);
        self.typeset(request);
        self.drain();
    }

    /// Syncs and runs queued effects synchronously, as the host's flush does.
    fn drain(&mut self) {
        loop {
            state::sync(&mut self.state, &mut self.effects);
            let Some(effect) = self.effects.pop() else {
                break;
            };
            match effect {
                Effect::Job(work) => {
                    let result = job::run(work);
                    job::complete(&mut self.state, result, &mut self.effects);
                }
                Effect::Quit => self.quit = true,
                Effect::Watch(dirs) => match &mut self.watcher {
                    Some((watcher, _)) => watch::watch(watcher, &dirs),
                    None => {}
                },
                Effect::WriteClipboard { clipboard, text } => {
                    self.clipboard[slot(clipboard)] = Some(text)
                }
                Effect::OpenUrl(url) => self.urls.push(url),
                Effect::Latex(request) => self.latex.push(request),
                Effect::Typeset(request) => match self.typesetting {
                    Typesetting::Run => self.typeset(request),
                    Typesetting::Hold => self.held.push(request),
                },
                Effect::ReadClipboard { clipboard, then } => {
                    let text = self.clipboard[slot(clipboard)].clone();
                    registers::clipboard_contents(&mut self.state, clipboard, then, text);
                }
                // The test clipboard holds text only.
                Effect::ReadClipboardImage { into } => {
                    state::insert::pasted(&mut self.state, into, None, &mut self.effects)
                }
            }
        }
    }

    /// Text of the focused pane's active tab, which every mode shares.
    pub fn view(&self) -> &TextView {
        match self.state.layout.focused().active_text() {
            Some(view) => view.text(),
            None => panic!("focused pane has no tab"),
        }
    }

    pub fn view_mut(&mut self) -> &mut TextView {
        match self.state.layout.focused_mut().active_text_mut() {
            Some(view) => view.text_mut(),
            None => panic!("focused pane has no tab"),
        }
    }

    /// The action an open confirm asks about.
    pub fn confirm(&self) -> Option<&Confirm> {
        match &self.state.overlay {
            Overlay::Confirm(confirm) => Some(confirm),
            Overlay::None | Overlay::Prompt(_) | Overlay::Picker(_) => None,
        }
    }

    pub fn doc(&self) -> &TextDoc {
        &self.state.buffers[self.view().buffer()].doc
    }

    pub fn modified(&self) -> bool {
        self.state.buffers[self.view().buffer()].is_modified()
    }

    pub fn focused_path(&self) -> Option<PathBuf> {
        let pane = &self.state.layout.panes()[self.state.layout.focus()];
        pane.active_text()
            .map(|view| self.state.buffers[view.buffer()].file.path.to_path_buf())
    }

    /// File names of `pane`'s tabs in bar order, diffs prefixed `±`, renderings `◉`, splits `◧` and the
    /// preview marked `*`.
    pub fn tabs(&self, pane: PaneId) -> Vec<String> {
        let target = &self.state.layout.panes()[pane];
        let preview = target.tabs.as_ref().and_then(|tabs| tabs.preview());
        target
            .items()
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let path = self.state.path_of(item.tab.opened());
                let name = path.file_name().unwrap().to_string_lossy();
                let kind = match &item.tab {
                    Tab::Text(text) => match text.shown() {
                        Shown::Source => "",
                        Shown::Diff => "±",
                        Shown::Render => "◉",
                        Shown::Split => "◧",
                    },
                    Tab::Ink(_) => "✎",
                    Tab::Image(_) => "▣",
                    Tab::Book(_) => "❧",
                    Tab::JsonCanvas(_) => "◫",
                };
                match preview == Some(index) {
                    true => format!("{kind}{name}*"),
                    false => format!("{kind}{name}"),
                }
            })
            .collect()
    }

    /// Tabs of the focused pane; see `tabs`.
    pub fn focused_tabs(&self) -> Vec<String> {
        self.tabs(self.state.layout.focus())
    }

    /// The open buffer at `path` relative to the root.
    pub fn buffer(&self, name: &str) -> BufferId {
        let path = self.state.project.root.path().join(name);
        self.state
            .buffers
            .iter()
            .find(|(_, buffer)| *buffer.file.path == path)
            .map(|(id, _)| id)
            .unwrap_or_else(|| panic!("{name} is not open"))
    }

    /// Text and selection in helix test notation.
    pub fn plain(&self) -> String {
        helix_core::test::plain(self.doc().text.clone(), &self.view().selection)
    }
}

/// Asserts that `keys` turn `before` into `after` (both in helix notation) in a `.txt` buffer.
#[track_caller]
pub fn check(before: &str, keys: &str, after: &str) {
    check_in("test.txt", before, keys, after)
}

/// Like helix's test harness, a trailing newline is added to both texts when missing.
#[track_caller]
pub fn check_in(name: &str, before: &str, keys: &str, after: &str) {
    // Markers are zero-width, so appending after them appends to the text.
    let terminate = |marked: &str| match helix_core::test::print(marked).0.ends_with('\n') {
        true => marked.to_owned(),
        false => format!("{marked}\n"),
    };
    let mut harness = Harness::with(name, &terminate(before));
    harness.keys(keys);
    let (text, selection) = helix_core::test::print(&terminate(after));
    assert_eq!(
        harness.plain(),
        helix_core::test::plain(text, &selection),
        "keys {keys:?} on {before:?}"
    );
}

fn special(name: &str) -> Key {
    let (mods, base) = match name.split_at_checked(2) {
        Some(("C-", base)) => (Mods::CTRL, base),
        Some(("A-", base)) => (Mods::ALT, base),
        Some(("S-", base)) => (Mods::SHIFT, base),
        _ => (Mods::empty(), name),
    };
    let code = match base {
        "esc" => KeyCode::Esc,
        "ret" => KeyCode::Enter,
        "bs" | "backspace" => KeyCode::Backspace,
        "del" => KeyCode::Delete,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        "minus" => KeyCode::Char('-'),
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        single if single.chars().count() == 1 => {
            KeyCode::Char(single.chars().next().expect("one char"))
        }
        other => panic!("unknown key <{other}>"),
    };
    Key { code, mods }
}
