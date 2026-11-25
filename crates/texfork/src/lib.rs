use std::cell::UnsafeCell;
use std::ffi::{CStr, CString, c_char, c_int};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use libc::FILE;
use model::latex::fork::{
    Answer, Checkpoint, CheckpointId, Command, DEFAULT_EVERY_MS, Digest, EVERY_ENV, FIRST_RUN,
    Failure, LineMark, MARKS, Mark, Marked, OFF_ENV, PAGES_SO_FAR, PageCount, Process, ROOTS_ENV,
    Read, Report, Resume, RunId, SOCKET_ENV, START_ENV, STOP, Seen, TERMINAL_ENV, UnsavedFiles,
};

type Fopen = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut FILE;
type Fclose = unsafe extern "C" fn(*mut FILE) -> c_int;
type Getc = unsafe extern "C" fn(*mut FILE) -> c_int;
type Rename = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type Remove = unsafe extern "C" fn(*const c_char) -> c_int;

unsafe extern "C" {
    static stdout: *mut FILE;
}

struct Global(UnsafeCell<Option<Shim>>);

// private: TeX engines are single-threaded. Only the engine thread uses this cell.
unsafe impl Sync for Global {}

static SHIM: Global = Global(UnsafeCell::new(None));

struct Shim {
    real: Real,
    config: Config,
    tracked: Vec<Tracked>,
    closed: Vec<Read>,
    connection: Option<UnixStream>,
    pages: PageCount,
    last: Instant,
    line: Option<LineMark>,
    unsaved: UnsavedFiles,
    stop_after: Option<PageCount>,
    process: Running,
    run: RunId,
}

struct Real {
    fopen: Fopen,
    fclose: Fclose,
    getc: Getc,
    rename: Rename,
    remove: Remove,
}

enum Config {
    Off,
    On {
        roots: Vec<PathBuf>,
        every: Duration,
    },
}

enum Running {
    Live,
    EndingEarly {
        out: PathBuf,
        so_far: PathBuf,
        pages: PageCount,
    },
}

struct Tracked {
    file: *mut FILE,
    id: FileId,
    path: PathBuf,
    mode: CString,
    role: Role,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId {
    device: u64,
    inode: u64,
}

#[derive(Clone, Copy)]
enum Role {
    Input {
        scope: Scope,
        digest: Digest,
        counted: u64,
        line: u32,
        start: LineStart,
    },
    Output,
}

#[derive(Clone, Copy)]
enum Scope {
    Project,
    Tree,
}

enum Outputs<'a> {
    InPlace,
    Into(&'a Path),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineStart {
    Yes,
    No,
}

struct Saved {
    offset: u64,
    role: Role,
}

fn shim() -> &'static mut Shim {
    // SAFETY: the engine calls in from one thread only, so no other reference is alive.
    let slot = unsafe { &mut *SHIM.0.get() };
    slot.get_or_insert_with(|| {
        let real = |name: &CStr| unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
        let config = match (std::env::var_os(OFF_ENV), std::env::var_os(ROOTS_ENV)) {
            (None, Some(roots)) => Config::On {
                roots: std::env::split_paths(&roots).collect(),
                every: Duration::from_millis(
                    (std::env::var(EVERY_ENV).ok())
                        .and_then(|every| every.parse().ok())
                        .unwrap_or(DEFAULT_EVERY_MS),
                ),
            },
            (Some(_), _) | (None, None) => Config::Off,
        };
        let start: Resume = (std::env::var(START_ENV).ok())
            .and_then(|start| serde_json::from_str(&start).ok())
            .unwrap_or_default();
        let out = unsafe { stdout };
        let terminal = (std::env::var_os(TERMINAL_ENV))
            .zip(file_id(out))
            .map(|(path, id)| Tracked {
                file: out,
                id,
                path: PathBuf::from(path),
                mode: c"w".to_owned(),
                role: Role::Output,
            });
        unsafe { libc::atexit(exiting) };
        let mut shim = Shim {
            // SAFETY: libc exports these symbols with exactly these signatures.
            real: unsafe {
                Real {
                    fopen: std::mem::transmute::<*mut libc::c_void, Fopen>(real(c"fopen")),
                    fclose: std::mem::transmute::<*mut libc::c_void, Fclose>(real(c"fclose")),
                    getc: std::mem::transmute::<*mut libc::c_void, Getc>(real(c"getc")),
                    rename: std::mem::transmute::<*mut libc::c_void, Rename>(real(c"rename")),
                    remove: std::mem::transmute::<*mut libc::c_void, Remove>(real(c"remove")),
                }
            },
            config,
            tracked: terminal.into_iter().collect(),
            closed: Vec::with_capacity(32),
            connection: None,
            pages: PageCount(0),
            last: Instant::now(),
            line: start.line,
            unsaved: start.unsaved,
            stop_after: start.stop_after,
            process: Running::Live,
            run: FIRST_RUN,
        };
        shim.connect();
        shim
    })
}

extern "C" fn exiting() {
    let shim = shim();
    let report = match shim.process {
        Running::Live => Report::Exiting,
        Running::EndingEarly { pages, .. } => Report::PagesSoFar { pages },
    };
    shim.send(&report);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fopen(path: *const c_char, mode: *const c_char) -> *mut FILE {
    let shim = shim();
    let name = unsafe { CStr::from_ptr(path) }
        .to_string_lossy()
        .into_owned();
    match MARKS.iter().find(|(marker, _)| name.ends_with(marker)) {
        Some((_, Marked::Page)) => {
            shim.pages = PageCount(shim.pages.0 + 1);
            shim.checkpoint(Mark::Page(shim.pages));
            match shim.stop_after {
                Some(pages) if pages == shim.pages => {
                    shim.stop_after = None;
                    match shim.end_early(Path::new(&name)) {
                        Some(stop) => unsafe { (shim.real.fopen)(stop.as_ptr(), mode) },
                        None => unsafe { (shim.real.fopen)(path, mode) },
                    }
                }
                Some(_) | None => unsafe { (shim.real.fopen)(path, mode) },
            }
        }
        Some((_, Marked::Preamble)) => {
            shim.checkpoint(Mark::Preamble);
            unsafe { (shim.real.fopen)(path, mode) }
        }
        Some((_, Marked::BeginDocument)) => {
            shim.checkpoint(Mark::BeginDocument);
            unsafe { (shim.real.fopen)(path, mode) }
        }
        None => {
            let full = std::path::absolute(&name);
            let instead = (full.as_ref().ok())
                .and_then(|full| shim.unsaved.copy_of(full))
                .and_then(|copy| CString::new(copy.as_os_str().as_encoded_bytes()).ok())
                .or_else(|| shim.aside(path));
            let file = match &instead {
                Some(instead) => unsafe { (shim.real.fopen)(instead.as_ptr(), mode) },
                None => unsafe { (shim.real.fopen)(path, mode) },
            };
            match (&shim.config, NonNull::new(file), full) {
                (Config::On { roots, .. }, Some(_), Ok(full)) => {
                    let mode = unsafe { CStr::from_ptr(mode) }.to_owned();
                    let scope = (roots.iter())
                        .find(|root| full.starts_with(root))
                        .map_or(Scope::Tree, |_| Scope::Project);
                    let role = match (mode.as_bytes().first(), scope) {
                        (Some(b'r'), scope) => Some(Role::Input {
                            scope,
                            digest: Digest::EMPTY,
                            counted: 0,
                            line: 1,
                            start: LineStart::Yes,
                        }),
                        (Some(_) | None, Scope::Project) => Some(Role::Output),
                        (Some(_) | None, Scope::Tree) => None,
                    };
                    shim.tracked
                        .extend(role.zip(file_id(file)).map(|(role, id)| Tracked {
                            file,
                            id,
                            path: full,
                            mode,
                            role,
                        }));
                }
                (Config::On { .. } | Config::Off, _, _) => {}
            }
            file
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fopen64(path: *const c_char, mode: *const c_char) -> *mut FILE {
    unsafe { fopen(path, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fclose(file: *mut FILE) -> c_int {
    let shim = shim();
    match shim.tracked.iter().position(|tracked| tracked.file == file) {
        Some(index) => {
            let tracked = shim.tracked.swap_remove(index);
            let ended = unsafe { libc::feof(file) };
            match (tracked.saved(&shim.unsaved), ended) {
                (
                    Saved {
                        role:
                            Role::Input {
                                scope: Scope::Project,
                                digest,
                                ..
                            },
                        ..
                    },
                    1..,
                ) => shim.closed.push(Read {
                    file: tracked.path,
                    seen: Seen::Closed { digest },
                }),
                (
                    Saved {
                        offset,
                        role:
                            Role::Input {
                                scope: Scope::Project,
                                digest,
                                ..
                            },
                    },
                    _,
                ) => shim.closed.push(Read {
                    file: tracked.path,
                    seen: Seen::Open { offset, digest },
                }),
                (
                    Saved {
                        role:
                            Role::Output
                            | Role::Input {
                                scope: Scope::Tree, ..
                            },
                        ..
                    },
                    _,
                ) => {}
            }
        }
        None => {}
    }
    unsafe { (shim.real.fclose)(file) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getc(file: *mut FILE) -> c_int {
    let shim = shim();
    let index = shim.tracked.iter().position(|tracked| tracked.file == file);
    let wanted = match (index.map(|index| &shim.tracked[index]), &shim.line) {
        (
            Some(Tracked {
                path,
                role:
                    Role::Input {
                        line,
                        start: LineStart::Yes,
                        ..
                    },
                ..
            }),
            Some(mark),
        ) if *line == mark.line && *path == mark.file => Some(mark.clone()),
        (Some(_) | None, _) => None,
    };
    match wanted {
        Some(mark) => {
            shim.line = None;
            shim.checkpoint(Mark::Line(mark));
        }
        None => {}
    }
    let byte = unsafe { (shim.real.getc)(file) };
    match (index.and_then(|index| shim.tracked.get_mut(index)), byte) {
        (
            Some(Tracked {
                role:
                    Role::Input {
                        digest,
                        counted,
                        line,
                        start,
                        ..
                    },
                ..
            }),
            0..=255,
        ) => {
            *digest = digest.add(byte as u8);
            *counted += 1;
            match byte as u8 {
                b'\n' => {
                    *line += 1;
                    *start = LineStart::Yes;
                }
                _ => *start = LineStart::No,
            }
        }
        (Some(_) | None, _) => {}
    }
    byte
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    let shim = shim();
    match (shim.aside(from), shim.aside(to)) {
        (Some(from), Some(to)) => unsafe { (shim.real.rename)(from.as_ptr(), to.as_ptr()) },
        (Some(from), None) => unsafe { (shim.real.rename)(from.as_ptr(), to) },
        (None, Some(to)) => unsafe { (shim.real.rename)(from, to.as_ptr()) },
        (None, None) => unsafe { (shim.real.rename)(from, to) },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn remove(path: *const c_char) -> c_int {
    let shim = shim();
    match shim.aside(path) {
        Some(path) => unsafe { (shim.real.remove)(path.as_ptr()) },
        None => unsafe { (shim.real.remove)(path) },
    }
}

impl Tracked {
    fn saved(&self, unsaved: &UnsavedFiles) -> Saved {
        let offset = unsafe { libc::ftello(self.file) }.max(0) as u64;
        let role = match self.role {
            Role::Input {
                scope: Scope::Tree, ..
            } => self.role,
            Role::Input { counted, .. } if counted == offset => self.role,
            Role::Input {
                scope, line, start, ..
            } => Role::Input {
                scope,
                digest: from_disk(unsaved.copy_of(&self.path).unwrap_or(&self.path), offset),
                counted: offset,
                line,
                start,
            },
            Role::Output => Role::Output,
        };
        Saved { offset, role }
    }
}

impl Shim {
    fn connect(&mut self) {
        self.connection =
            (std::env::var_os(SOCKET_ENV)).and_then(|path| UnixStream::connect(path).ok());
        let pid = unsafe { libc::getpid() };
        let process = match self.process {
            Running::Live => Process::Running,
            Running::EndingEarly { .. } => Process::EndingEarly,
        };
        let run = self.run;
        self.send(&Report::Hello { pid, run, process });
        let mut answer = Vec::with_capacity(16);
        let mut byte = [0u8];
        let answered = (self.connection.as_mut()).map(|connection| {
            loop {
                match connection.read(&mut byte) {
                    Ok(1) if byte[0] == b'\n' => {
                        break serde_json::from_slice::<Answer>(&answer).ok();
                    }
                    Ok(1) => answer.push(byte[0]),
                    Ok(_) | Err(_) => break None,
                }
            }
        });
        match answered {
            None | Some(Some(Answer::Continue)) => {}
            Some(Some(Answer::Discard) | None) => unsafe { libc::_exit(0) },
        }
    }

    fn absent(&mut self, path: *const c_char) {
        let roots = match (&self.config, &self.process) {
            (Config::On { roots, .. }, Running::Live) => roots,
            (Config::On { .. }, Running::EndingEarly { .. }) | (Config::Off, _) => return,
        };
        let name = unsafe { CStr::from_ptr(path) }
            .to_string_lossy()
            .into_owned();
        let full = std::path::absolute(name).ok().filter(|full| {
            roots.iter().any(|root| full.starts_with(root))
                && !(self.closed.iter()).any(|read| read.file == *full && read.seen == Seen::Absent)
        });
        self.closed.extend(full.map(|file| Read {
            file,
            seen: Seen::Absent,
        }));
    }

    fn drop_stale(&mut self) {
        self.tracked
            .retain(|tracked| file_id(tracked.file) == Some(tracked.id));
    }

    fn send(&mut self, report: &Report) {
        match (&mut self.connection, serde_json::to_vec(report)) {
            (Some(connection), Ok(mut line)) => {
                line.push(b'\n');
                let _ = connection.write_all(&line);
            }
            (Some(_), Err(_)) | (None, _) => {}
        }
    }

    fn aside(&self, path: *const c_char) -> Option<CString> {
        let (out, so_far) = match &self.process {
            Running::EndingEarly { out, so_far, .. } => (out, so_far),
            Running::Live => return None,
        };
        let path = Path::new(unsafe { CStr::from_ptr(path) }.to_str().ok()?);
        let full = std::path::absolute(path).ok()?;
        match full.parent() {
            Some(parent) if parent == out => CString::new(
                so_far
                    .join(full.file_name()?)
                    .into_os_string()
                    .into_encoded_bytes(),
            )
            .ok(),
            Some(_) | None => None,
        }
    }

    fn checkpoint(&mut self, at: Mark) {
        let every = match &self.config {
            Config::On { every, .. } => *every,
            Config::Off => return,
        };
        match at {
            Mark::Preamble | Mark::Page(_) if self.last.elapsed() < every => return,
            Mark::Preamble | Mark::Page(_) | Mark::BeginDocument | Mark::Line(_) => {}
        }
        unsafe { libc::fflush(std::ptr::null_mut()) };
        self.drop_stale();
        let saved: Vec<Saved> = (self.tracked.iter())
            .map(|tracked| tracked.saved(&self.unsaved))
            .collect();
        let open =
            (self.tracked.iter().zip(&saved)).filter_map(|(tracked, saved)| match saved.role {
                Role::Input {
                    scope: Scope::Project,
                    digest,
                    ..
                } => Some(Read {
                    file: tracked.path.clone(),
                    seen: Seen::Open {
                        offset: saved.offset,
                        digest,
                    },
                }),
                Role::Input {
                    scope: Scope::Tree, ..
                }
                | Role::Output => None,
            });
        let reads: Vec<Read> = open.chain(self.closed.iter().cloned()).collect();
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        let id = CheckpointId(now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64);
        match unsafe { libc::fork() } {
            0 => {
                self.connect();
                self.last = Instant::now();
            }
            -1 => {}
            _ => {
                self.send(&Report::Checkpoint(Checkpoint { id, at, reads }));
                unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
                self.frozen(&saved);
            }
        }
    }

    fn end_early(&mut self, marker: &Path) -> Option<CString> {
        let out = std::path::absolute(marker).ok()?.parent()?.to_owned();
        let so_far = out.join(PAGES_SO_FAR);
        let stop = CString::new(out.join(STOP).into_os_string().into_encoded_bytes()).ok()?;
        unsafe { libc::fflush(std::ptr::null_mut()) };
        self.drop_stale();
        match unsafe { libc::fork() } {
            0 => {
                self.config = Config::Off;
                self.line = None;
                self.process = Running::EndingEarly {
                    out,
                    so_far: so_far.clone(),
                    pages: self.pages,
                };
                let saved: Vec<Saved> = (self.tracked.iter())
                    .map(|tracked| tracked.saved(&self.unsaved))
                    .collect();
                let moved = self.restore(&saved, Outputs::Into(&so_far));
                self.connect();
                match moved {
                    Ok(()) => Some(stop),
                    Err(file) => {
                        self.send(&Report::Failed(Failure::Restore { file }));
                        unsafe { libc::_exit(1) }
                    }
                }
            }
            _ => None,
        }
    }

    fn frozen(&mut self, saved: &[Saved]) {
        let Some(connection) = self
            .connection
            .as_ref()
            .and_then(|connection| connection.try_clone().ok())
        else {
            unsafe { libc::_exit(0) }
        };
        for line in BufReader::new(connection).lines() {
            let command = line
                .ok()
                .and_then(|line| serde_json::from_str::<Command>(&line).ok());
            match command {
                Some(Command::Resume { run, resume }) => match unsafe { libc::fork() } {
                    0 => {
                        self.run = run;
                        self.unsaved = resume.unsaved;
                        let restored = self.restore(saved, Outputs::InPlace);
                        self.connect();
                        match restored {
                            Ok(()) => {
                                self.line = resume.line;
                                self.stop_after = resume.stop_after;
                                self.last = Instant::now();
                                return;
                            }
                            Err(file) => {
                                self.send(&Report::Failed(Failure::Restore { file }));
                                unsafe { libc::_exit(1) }
                            }
                        }
                    }
                    -1 => self.send(&Report::Failed(Failure::Fork)),
                    _ => {}
                },
                Some(Command::Discard) | None => unsafe { libc::_exit(0) },
            }
        }
        unsafe { libc::_exit(0) }
    }

    fn restore(&mut self, saved: &[Saved], outputs: Outputs) -> Result<(), PathBuf> {
        for (tracked, saved) in self.tracked.iter_mut().zip(saved) {
            let offset = saved.offset;
            match saved.role {
                Role::Input { .. } => {
                    let from = self.unsaved.copy_of(&tracked.path).unwrap_or(&tracked.path);
                    let from = CString::new(from.as_os_str().as_encoded_bytes())
                        .map_err(|_| tracked.path.clone())?;
                    let reopened = unsafe {
                        libc::freopen(from.as_ptr(), tracked.mode.as_ptr(), tracked.file)
                    };
                    NonNull::new(reopened).ok_or_else(|| tracked.path.clone())?;
                    tracked.id = file_id(tracked.file).ok_or_else(|| tracked.path.clone())?;
                }
                Role::Output => {
                    let to = match outputs {
                        Outputs::InPlace => tracked.path.clone(),
                        Outputs::Into(dir) => {
                            dir.join(tracked.path.file_name().unwrap_or_default())
                        }
                    };
                    let failed = || tracked.path.clone();
                    let fd = unsafe { libc::fileno(tracked.file) };
                    let source =
                        std::fs::File::open(format!("/proc/self/fd/{fd}")).map_err(|_| failed())?;
                    match std::fs::remove_file(&to) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return Err(failed()),
                    }
                    let fresh = (std::fs::OpenOptions::new().read(true).write(true))
                        .create_new(true)
                        .open(&to)
                        .map_err(|_| failed())?;
                    let mut from: libc::loff_t = 0;
                    while (from as u64) < offset {
                        let copied = unsafe {
                            libc::copy_file_range(
                                source.as_raw_fd(),
                                &mut from,
                                fresh.as_raw_fd(),
                                std::ptr::null_mut(),
                                (offset - from as u64) as usize,
                                0,
                            )
                        };
                        match copied {
                            1.. => {}
                            _ => return Err(failed()),
                        }
                    }
                    match unsafe { libc::dup2(fresh.as_raw_fd(), fd) } {
                        -1 => return Err(failed()),
                        _ => {}
                    }
                    tracked.id = file_id(tracked.file).ok_or_else(failed)?;
                    tracked.path = to;
                }
            }
            match unsafe { libc::fseeko(tracked.file, offset as i64, libc::SEEK_SET) } {
                0 => {}
                _ => return Err(tracked.path.clone()),
            }
            tracked.role = saved.role;
        }
        Ok(())
    }
}

fn file_id(file: *mut FILE) -> Option<FileId> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    match unsafe { libc::fstat(libc::fileno(file), stat.as_mut_ptr()) } {
        0 => {
            // SAFETY: fstat filled `stat` because it returned 0.
            let stat = unsafe { stat.assume_init() };
            Some(FileId {
                device: stat.st_dev,
                inode: stat.st_ino,
            })
        }
        _ => None,
    }
}

fn from_disk(path: &Path, length: u64) -> Digest {
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|file| file.take(length).read_to_end(&mut bytes));
    match read {
        Ok(_) => Digest::of(&bytes),
        Err(_) => Digest::EMPTY,
    }
}

type Access = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type Stat = unsafe extern "C" fn(*const c_char, *mut libc::stat) -> c_int;
type Stat64 = unsafe extern "C" fn(*const c_char, *mut libc::stat64) -> c_int;

static ACCESS: OnceLock<Access> = OnceLock::new();
static STAT: OnceLock<Stat> = OnceLock::new();
static STAT64: OnceLock<Stat64> = OnceLock::new();

#[unsafe(no_mangle)]
pub unsafe extern "C" fn access(path: *const c_char, mode: c_int) -> c_int {
    // SAFETY: libc exports `access` with exactly this signature.
    let real = ACCESS.get_or_init(|| unsafe { std::mem::transmute(next(c"access")) });
    let result = unsafe { real(path, mode) };
    probed(path, result);
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn stat(path: *const c_char, buf: *mut libc::stat) -> c_int {
    // SAFETY: libc exports `stat` with exactly this signature.
    let real = STAT.get_or_init(|| unsafe { std::mem::transmute(next(c"stat")) });
    let result = unsafe { real(path, buf) };
    probed(path, result);
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn stat64(path: *const c_char, buf: *mut libc::stat64) -> c_int {
    // SAFETY: libc exports `stat64` with exactly this signature.
    let real = STAT64.get_or_init(|| unsafe { std::mem::transmute(next(c"stat64")) });
    let result = unsafe { real(path, buf) };
    probed(path, result);
    result
}

fn next(name: &CStr) -> *mut libc::c_void {
    unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) }
}

fn probed(path: *const c_char, result: c_int) {
    let errno = std::io::Error::last_os_error().raw_os_error();
    // SAFETY: the engine calls in from one thread only, so no other reference is alive.
    let shim = unsafe { &mut *SHIM.0.get() };
    match (shim.as_mut(), result, errno) {
        (Some(shim), -1, Some(libc::ENOENT)) => shim.absent(path),
        _ => {}
    }
}
