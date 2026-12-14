use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use model::latex::fork::{
    Answer, Checkpoint, CheckpointId, Command as Order, Digest, EVERY_ENV, FIRST_RUN, Failure,
    HOOKS, MARKS, Mark, OFF_ENV, PAGES_SO_FAR, PageCount, Process, ROOTS_ENV, Report, Resume,
    RunId, SOCKET_ENV, START_ENV, STOP, STOP_TEXT, TERMINAL_ENV, newest_valid,
};
use model::latex::{Engine, Main};

use crate::latex::hooks;
use crate::latex::programs::Programs;
use crate::latex::tree::Tree;

pub const FORK_HOOKS: &str = include_str!("edt-fork.tex");
pub const SOURCE_DATE: &str = "1700000000";
pub const LIBRARY_ENV: &str = "EDT_TEXFORK";
pub const TERMINAL: &str = "edt-terminal";
pub const CARRIED: [&str; 5] = ["aux", "toc", "out", "lof", "lot"];
pub const RUN_LIMIT: Duration = Duration::from_secs(120);
pub const HELLO_LIMIT: Duration = Duration::from_secs(10);
pub const POLL: Duration = Duration::from_millis(10);
pub const BUDGET: usize = 32;
pub const SOCKETS_ENV: &str = "XDG_RUNTIME_DIR";
pub const SOCKET_PATH_LIMIT: usize = 108;

static SESSIONS: AtomicU64 = AtomicU64::new(0);

pub struct Session {
    pub number: u64,
    events: Receiver<Event>,
    held: Vec<Held>, // private: each entry is a frozen process that is alive. Only `Session` adds or removes them.
    pids: HashMap<usize, i32>, // private: it names the processes `Drop` must stop.
    open: HashMap<usize, Open>, // private: it holds the processes of the current run. Superseding kills exactly these.
    root: Child,
    budget: usize,
    out: PathBuf,
    socket: PathBuf, // private: `Drop` wakes the listener through it and removes it.
    last_complete: AuxFiles, // private: it must hold the aux files of the last finished run. Only a finished run replaces it.
    run: RunId, // private: only processes of this run may continue. Superseding moves it on, so orphans of a killed run stop.
    next: u64,
}

struct Held {
    index: usize,
    checkpoint: Checkpoint,
    connection: UnixStream,
}

struct Open {
    stream: UnixStream,
    joined: Option<Joined>,
}

#[derive(Clone, Copy)]
struct Joined {
    run: RunId,
    process: Process,
}

enum Event {
    Connected(usize, UnixStream),
    Report(usize, Report),
    Closed(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildFolder(PathBuf); // private: the engine runs in the project folder, so a relative build folder would resolve there instead.

pub struct TexforkLibrary {
    pub path: PathBuf,
}

#[derive(PartialEq, Eq)]
pub struct AuxFiles(pub Vec<(OsString, Vec<u8>)>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Still {
    Wanted,
    Superseded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Finished,
    Superseded,
}

pub struct Ran {
    pub from: Option<CheckpointId>,
    pub took: Duration,
    pub end: End,
}

#[derive(Debug, thiserror::Error)]
pub enum ForkError {
    #[error("{}: {reason}", .path.display())]
    Io {
        path: PathBuf,
        reason: std::io::Error,
    },
    #[error("the engine run did not finish within {0:?}")]
    Stuck(Duration),
    #[error("no checkpoint is still valid; start a fresh session")]
    NoCheckpoint,
    #[error(transparent)]
    Failed(Failure),
    #[error("{} or {} holds a path separator", .root.display(), .out.display())]
    Separator { root: PathBuf, out: PathBuf },
    #[error("the engine did not load {}; it may be statically linked", .library.display())]
    NotPreloaded { library: PathBuf },
    #[error("{} is too long for a socket path", .path.display())]
    SocketPath { path: PathBuf },
    #[error("the build folder {} must be an absolute path", .path.display())]
    RelativeFolder { path: PathBuf },
}

pub struct Start<'a> {
    pub tree: &'a Tree,
    pub programs: &'a Programs,
    pub library: &'a Path,
    pub main: &'a Main,
    pub out: &'a BuildFolder,
    pub engine: Engine,
    pub every: Duration,
    pub resume: Resume,
    pub checkpoints: Checkpoints,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checkpoints {
    On,
    Off,
}

enum Run {
    Going,
    Joined,
    PagesSoFar(PageCount),
    Ended,
    Failed(Failure),
}

impl BuildFolder {
    pub fn new(path: PathBuf) -> Result<BuildFolder, ForkError> {
        match path.components().next() {
            Some(Component::RootDir) => Ok(BuildFolder(path)),
            Some(_) | None => Err(ForkError::RelativeFolder { path }),
        }
    }

    pub fn child(&self, name: &str) -> BuildFolder {
        BuildFolder(self.0.join(name))
    }
}

impl std::ops::Deref for BuildFolder {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for BuildFolder {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for BuildFolder {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl TexforkLibrary {
    pub fn install(bytes: &[u8], dir: &Path) -> Result<TexforkLibrary, ForkError> {
        let path = dir.join(format!("libtexfork-{:016x}.so", Digest::of(bytes).0));
        match std::fs::metadata(&path) {
            Ok(_) => {}
            Err(_) => {
                std::fs::create_dir_all(dir).map_err(|reason| ForkError::Io {
                    path: dir.to_owned(),
                    reason,
                })?;
                replace(&path, bytes)?;
            }
        }
        Ok(TexforkLibrary { path })
    }
}

impl AuxFiles {
    pub fn take(out: &Path) -> Result<AuxFiles, ForkError> {
        let io = |reason| ForkError::Io {
            path: out.to_owned(),
            reason,
        };
        let mut files = Vec::new();
        for entry in std::fs::read_dir(out).map_err(io)? {
            let path = entry.map_err(io)?.path();
            match path.extension() {
                Some(extension) if CARRIED.iter().any(|carried| extension == *carried) => {
                    let bytes = std::fs::read(&path).map_err(io)?;
                    files.push((path.file_name().unwrap_or_default().to_owned(), bytes));
                }
                Some(_) | None => {}
            }
        }
        files.sort_unstable();
        Ok(AuxFiles(files))
    }

    pub fn restore(&self, out: &Path) -> Result<(), ForkError> {
        let now = AuxFiles::take(out)?;
        let stray = (now.0.iter()).filter(|(name, _)| !self.0.iter().any(|(kept, _)| kept == name));
        for (name, _) in stray {
            std::fs::remove_file(out.join(name)).map_err(|reason| ForkError::Io {
                path: out.join(name),
                reason,
            })?;
        }
        for (name, bytes) in &self.0 {
            replace(&out.join(name), bytes)?;
        }
        Ok(())
    }
}

// Frozen copies may hold the old file open, so the new bytes get a new file.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<(), ForkError> {
    let io = |reason| ForkError::Io {
        path: path.to_owned(),
        reason,
    };
    let mut new = path.as_os_str().to_owned();
    new.push(".edt-new");
    std::fs::write(&new, bytes).map_err(io)?;
    std::fs::rename(&new, path).map_err(io)
}

impl Session {
    pub fn start(
        start: Start,
        still: &mut dyn FnMut() -> Still,
        pages_so_far: &mut dyn FnMut(PageCount),
    ) -> Result<(Session, Ran), ForkError> {
        let _span =
            tracing::info_span!("latex fork start", main = %start.main.file().display()).entered();
        let out: &Path = start.out;
        let io = |path: &Path| {
            let path = path.to_owned();
            move |reason| ForkError::Io { path, reason }
        };
        std::fs::create_dir_all(out.join(PAGES_SO_FAR)).map_err(io(&out.join(PAGES_SO_FAR)))?;
        let fork_hooks = out.join(HOOKS);
        std::fs::write(&fork_hooks, FORK_HOOKS).map_err(io(&fork_hooks))?;
        let records = out.join(hooks::FILE);
        std::fs::write(&records, hooks::HOOKS).map_err(io(&records))?;
        for (marker, _) in MARKS {
            let path = out.join(marker);
            std::fs::write(&path, "").map_err(io(&path))?;
        }
        let stop = out.join(STOP);
        std::fs::write(&stop, STOP_TEXT).map_err(io(&stop))?;
        let terminal = out.join(TERMINAL);
        let terminal_file = std::fs::File::create(&terminal).map_err(io(&terminal))?;
        let sockets = match std::env::var_os(SOCKETS_ENV) {
            Some(dir) => PathBuf::from(dir).join("edt"),
            None => std::env::temp_dir().join(format!("edt-{}", unsafe { libc::geteuid() })),
        };
        std::fs::create_dir_all(&sockets).map_err(io(&sockets))?;
        std::fs::set_permissions(&sockets, std::fs::Permissions::from_mode(0o700))
            .map_err(io(&sockets))?;
        let session = SESSIONS.fetch_add(1, Ordering::Relaxed);
        let socket = sockets.join(format!("texfork-{}-{session}.sock", std::process::id()));
        match socket.as_os_str().len() {
            length if length < SOCKET_PATH_LIMIT => {}
            _ => return Err(ForkError::SocketPath { path: socket }),
        }
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).map_err(io(&socket))?;
        let (sender, events) = mpsc::channel();
        let named = move || std::thread::Builder::new().name(format!("texfork-{session}"));
        named()
            .spawn(move || {
                for (index, stream) in listener.incoming().flatten().enumerate() {
                    let reader = match stream.try_clone() {
                        Ok(reader) => reader,
                        Err(_) => continue,
                    };
                    match sender.send(Event::Connected(index, stream)) {
                        Ok(()) => {}
                        Err(_) => return,
                    }
                    let sender = sender.clone();
                    let reading = named().spawn(move || {
                        for line in BufReader::new(reader).lines() {
                            let line = match line {
                                Ok(line) => line,
                                Err(_) => break,
                            };
                            match serde_json::from_str::<Report>(&line) {
                                Ok(report) => match sender.send(Event::Report(index, report)) {
                                    Ok(()) => {}
                                    Err(_) => return,
                                },
                                Err(error) => {
                                    tracing::warn!(%error, line, "an unreadable fork report")
                                }
                            }
                        }
                        let _ = sender.send(Event::Closed(index));
                    });
                    match reading {
                        Ok(_) => {}
                        Err(error) => tracing::warn!(%error, "a fork connection has no reader"),
                    }
                }
            })
            .map_err(io(&socket))?;
        let input = format!(
            "\\def\\edtforkdir{{{}}}\\input{{{}}}\\input{{{}}}\\input{{{}}}",
            out.display(),
            fork_hooks.display(),
            records.display(),
            start.main.relative().display()
        );
        let roots =
            std::env::join_paths([start.main.root(), out]).map_err(|_| ForkError::Separator {
                root: start.main.root().to_owned(),
                out: out.to_owned(),
            })?;
        let resume = serde_json::to_string(&start.resume).map_err(|error| ForkError::Io {
            path: out.to_owned(),
            reason: error.into(),
        })?;
        let mut command = Command::new(start.programs.path(start.engine.program()));
        command
            .current_dir(start.main.root())
            .envs(start.tree.env())
            .env("PATH", start.programs.dir())
            .env("TEXMFOUTPUT", out)
            .env("max_print_line", "100000")
            .env("SOURCE_DATE_EPOCH", SOURCE_DATE)
            .env("FORCE_SOURCE_DATE", "1")
            .env("LD_PRELOAD", start.library)
            .env(SOCKET_ENV, &socket)
            .env(ROOTS_ENV, roots)
            .env(EVERY_ENV, start.every.as_millis().to_string())
            .env(START_ENV, resume)
            .env(TERMINAL_ENV, &terminal)
            .arg(format!("-fmt={}", start.engine.format()))
            .arg(format!("-progname={}", start.engine.format()))
            .args([
                "-interaction=nonstopmode",
                "-file-line-error",
                "-synctex=-1",
                "-recorder",
            ])
            .arg(format!("-output-directory={}", out.display()))
            .arg(format!("-jobname={}", start.main.job()))
            .stdin(Stdio::null())
            .stdout(terminal_file)
            .stderr(Stdio::null());
        match start.engine {
            Engine::XeTex => {
                command.arg("-no-pdf");
            }
            Engine::PdfTex | Engine::LuaTex => {}
        }
        match start.checkpoints {
            Checkpoints::On => {}
            Checkpoints::Off => {
                command.env(OFF_ENV, "1");
            }
        }
        command.arg(input);
        let last_complete = AuxFiles::take(out)?;
        let began = Instant::now();
        let root = command.spawn().map_err(io(start.programs.dir()))?;
        let mut session = Session {
            number: session,
            events,
            held: Vec::with_capacity(BUDGET),
            pids: HashMap::new(),
            open: HashMap::new(),
            root,
            budget: BUDGET,
            out: out.to_owned(),
            socket,
            last_complete,
            run: FIRST_RUN,
            next: FIRST_RUN.0,
        };
        let deadline = began + HELLO_LIMIT;
        loop {
            let not_preloaded = || ForkError::NotPreloaded {
                library: start.library.to_owned(),
            };
            match (session.root.try_wait(), session.events.recv_timeout(POLL)) {
                (_, Ok(event)) => match session.absorb(event) {
                    Run::Joined => break,
                    Run::Going | Run::PagesSoFar(_) | Run::Ended => {}
                    Run::Failed(failure) => return Err(ForkError::Failed(failure)),
                },
                (Ok(Some(_)), Err(_)) => return Err(not_preloaded()),
                (Ok(None) | Err(_), Err(_)) if Instant::now() > deadline => {
                    return Err(not_preloaded());
                }
                (Ok(None) | Err(_), Err(_)) => {}
            }
        }
        let end = session.finish_run(still, pages_so_far)?;
        Ok((
            session,
            Ran {
                from: None,
                took: began.elapsed(),
                end,
            },
        ))
    }

    pub fn checkpoints(&self) -> impl Iterator<Item = &Checkpoint> {
        self.held.iter().map(|held| &held.checkpoint)
    }

    pub fn edit(
        &mut self,
        resume: Resume,
        still: &mut dyn FnMut() -> Still,
        pages_so_far: &mut dyn FnMut(PageCount),
    ) -> Result<Ran, ForkError> {
        let _span = tracing::info_span!("latex fork edit").entered();
        let began = Instant::now();
        while let Ok(event) = self.events.try_recv() {
            self.absorb(event);
        }
        let mut files: HashMap<PathBuf, Option<Vec<u8>>> = HashMap::new();
        let mut read = |path: &Path| {
            let from = resume.unsaved.copy_of(path).unwrap_or(path);
            (files.entry(path.to_owned()))
                .or_insert_with(|| std::fs::read(from).ok())
                .clone()
        };
        let chosen = newest_valid(self.checkpoints(), &mut read).ok_or(ForkError::NoCheckpoint)?;
        let (keep, drop): (Vec<Held>, Vec<Held>) = (std::mem::take(&mut self.held).into_iter())
            .partition(|held| held.checkpoint.id <= chosen);
        self.held = keep;
        for mut held in drop {
            send(&mut held.connection, serde_json::to_vec(&Order::Discard));
        }
        let run = self.next_run();
        self.run = run;
        let held = (self.held.iter_mut())
            .find(|held| held.checkpoint.id == chosen)
            .ok_or(ForkError::NoCheckpoint)?;
        send(
            &mut held.connection,
            serde_json::to_vec(&Order::Resume { run, resume }),
        );
        let end = self.finish_run(still, pages_so_far)?;
        Ok(Ran {
            from: Some(chosen),
            took: began.elapsed(),
            end,
        })
    }

    fn finish_run(
        &mut self,
        still: &mut dyn FnMut() -> Still,
        pages_so_far: &mut dyn FnMut(PageCount),
    ) -> Result<End, ForkError> {
        let deadline = Instant::now() + RUN_LIMIT;
        let end = loop {
            match self.events.recv_timeout(POLL) {
                Ok(event) => match self.absorb(event) {
                    Run::Ended => break End::Finished,
                    Run::Going | Run::Joined => {}
                    Run::PagesSoFar(pages) => pages_so_far(pages),
                    Run::Failed(failure) => return Err(ForkError::Failed(failure)),
                },
                Err(RecvTimeoutError::Disconnected) => return Err(ForkError::Stuck(RUN_LIMIT)),
                Err(RecvTimeoutError::Timeout) if Instant::now() > deadline => {
                    return Err(ForkError::Stuck(RUN_LIMIT));
                }
                Err(RecvTimeoutError::Timeout) => match still() {
                    Still::Wanted => {}
                    Still::Superseded => break End::Superseded,
                },
            }
        };
        match end {
            End::Finished => self.last_complete = AuxFiles::take(&self.out)?,
            End::Superseded => {
                self.run = self.next_run();
                let mut killed: Vec<usize> = self.open.keys().copied().collect();
                for pid in (killed.iter()).filter_map(|index| self.pids.get(index)) {
                    unsafe { libc::kill(*pid, libc::SIGKILL) };
                }
                while !killed.is_empty() {
                    match self.events.recv_timeout(RUN_LIMIT) {
                        Ok(event) => {
                            match &event {
                                Event::Closed(index) => killed.retain(|killed| killed != index),
                                Event::Connected(..) | Event::Report(..) => {}
                            }
                            self.absorb(event);
                        }
                        Err(_) => return Err(ForkError::Stuck(RUN_LIMIT)),
                    }
                }
                self.last_complete.restore(&self.out)?;
            }
        }
        while self.held.len() > self.budget {
            let index = (1..self.held.len())
                .find(|index| {
                    matches!(
                        self.held[*index].checkpoint.at,
                        Mark::Preamble | Mark::Page(_)
                    )
                })
                .unwrap_or(1);
            let mut held = self.held.remove(index);
            send(&mut held.connection, serde_json::to_vec(&Order::Discard));
        }
        Ok(end)
    }

    fn current(&self, index: usize) -> Option<Process> {
        let joined = self.open.get(&index)?.joined?;
        (joined.run == self.run).then_some(joined.process)
    }

    fn next_run(&mut self) -> RunId {
        self.next += 1;
        RunId(self.next)
    }

    fn absorb(&mut self, event: Event) -> Run {
        match event {
            Event::Connected(index, stream) => {
                self.open.insert(
                    index,
                    Open {
                        stream,
                        joined: None,
                    },
                );
                Run::Going
            }
            Event::Report(index, Report::Hello { pid, run, process }) => {
                self.pids.insert(index, pid);
                let answer = match run {
                    run if run == self.run => Answer::Continue,
                    _ => Answer::Discard,
                };
                match self.open.get_mut(&index) {
                    Some(open) => {
                        open.joined = Some(Joined { run, process });
                        send(&mut open.stream, serde_json::to_vec(&answer));
                    }
                    None => tracing::warn!(index, "a hello from an unknown connection"),
                }
                Run::Joined
            }
            Event::Report(index, Report::Checkpoint(checkpoint)) => {
                match self.open.remove(&index) {
                    Some(open) => self.held.push(Held {
                        index,
                        checkpoint,
                        connection: open.stream,
                    }),
                    None => tracing::warn!(index, "a checkpoint from an unknown connection"),
                }
                self.held.sort_by_key(|held| held.checkpoint.id);
                Run::Going
            }
            Event::Report(index, Report::PagesSoFar { pages }) => {
                let current = self.current(index);
                self.open.remove(&index);
                self.pids.remove(&index);
                match current {
                    Some(_) => Run::PagesSoFar(pages),
                    None => Run::Going,
                }
            }
            Event::Report(index, Report::Exiting) => {
                let current = self.current(index);
                self.open.remove(&index);
                self.pids.remove(&index);
                match current {
                    Some(_) => Run::Ended,
                    None => Run::Going,
                }
            }
            Event::Report(index, Report::Failed(failure)) => {
                let current = self.current(index);
                self.open.remove(&index);
                match current {
                    Some(_) => Run::Failed(failure),
                    None => Run::Going,
                }
            }
            Event::Closed(index) => {
                let current = self.current(index);
                self.held.retain(|held| held.index != index);
                self.open.remove(&index);
                self.pids.remove(&index);
                match current {
                    Some(Process::Running) => Run::Ended,
                    Some(Process::EndingEarly) | None => Run::Going,
                }
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for held in &mut self.held {
            send(&mut held.connection, serde_json::to_vec(&Order::Discard));
        }
        for pid in self.pids.values() {
            unsafe { libc::kill(*pid, libc::SIGTERM) };
        }
        let _ = self.root.kill();
        let _ = self.root.wait();
        drop(std::mem::replace(&mut self.events, mpsc::channel().1));
        let _ = UnixStream::connect(&self.socket);
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn send(connection: &mut UnixStream, line: Result<Vec<u8>, serde_json::Error>) {
    match line {
        Ok(mut line) => {
            line.push(b'\n');
            let _ = connection.write_all(&line);
        }
        Err(error) => tracing::warn!(%error, "an unwritable fork order"),
    }
}
