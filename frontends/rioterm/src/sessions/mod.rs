//! Terminals that outlive Rio.
//!
//! The programs run under the session [`holder`], a process of its own
//! that keeps their ptys open whatever happens to Rio. Rio saves what it
//! would need to bring each terminal back as it goes, so there is no
//! point at which it has to be asked to: killed, crashed or terminated,
//! the next Rio claims the sessions and puts the windows back.
//!
//! Closing is what ends a session: a [`Session`] dropped, by its pane,
//! tab or window closing or by quitting, takes its program with it.

mod holder;
pub mod layout;
mod protocol;

use holder::{memory_file, pipe, Holder};
use protocol::{Reply, Request};
use rio_backend::crosswords::snapshot::{record, Journal};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use teletypewriter::{create_held_pty, open_pty, ChildCommand, Pty};

/// The argument that makes this program the session holder.
const HOLD: &str = "--hold-sessions";
/// The holder answers at once; one that doesn't is not waited for.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// A journal this long is replaced by a snapshot,
const JOURNAL_LIMIT: u64 = 8 * 1024 * 1024;
/// or this long, when the snapshot would lose images.
const LOSSY_JOURNAL_LIMIT: u64 = 64 * 1024 * 1024;

static CLIENT: OnceLock<Client> = OnceLock::new();
/// Sessions dropped from here on are not closed: Rio is going away
/// without the user having asked for it.
static KEEP: AtomicBool = AtomicBool::new(false);

/// The holder's connection, if terminals are to outlive Rio.
pub fn client() -> Option<&'static Client> {
    CLIENT.get()
}

/// Have the terminals of this Rio outlive it.
pub fn enable() {
    // The holder would run programs in the sandbox, not on the host.
    if teletypewriter::in_flatpak() {
        return;
    }
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())
    else {
        tracing::warn!("no XDG_RUNTIME_DIR: terminals won't survive Rio");
        return;
    };
    let _ = CLIENT.set(Client::new(Path::new(&runtime).join("rio")));
    if let Err(err) = exit_on_signals() {
        tracing::warn!("could not handle termination signals: {err}");
    }
}

/// After how many attempts in a row that Rio died of a session is restored
/// without what followed its snapshot, and without the snapshot too.
const JOURNAL_ATTEMPTS: u32 = 4;
const SNAPSHOT_ATTEMPTS: u32 = 5;

/// Keep the sessions whatever is dropped from here on.
pub fn keep() {
    KEEP.store(true, Ordering::Relaxed);
}

/// Being told to terminate ends Rio but not its terminals. Nothing has to
/// be saved then, only what was just read has to get to the journals.
fn exit_on_signals() -> io::Result<()> {
    let mut signals = vec![libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
    // One that is ignored, as under nohup, stays ignored.
    signals.retain(|signal| unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(*signal, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction != libc::SIG_IGN
    });
    let mut signals = signal_hook::iterator::Signals::new(signals)?;
    let spawned = std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let Some(signal) = signals.forever().next() else {
                return;
            };
            rio_backend::performer::stop_reading(Duration::from_secs(2));
            // Answers to what was read are on their way to the programs.
            std::thread::sleep(Duration::from_millis(10));
            // SAFETY: ends the process, running nothing else: dropping
            // the terminals would close them.
            unsafe { libc::_exit(128 + signal) }
        });
    spawned.map(drop)
}

/// Run as the session holder if that is what the arguments ask for.
pub fn hold_if_asked() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(HOLD)) {
        return false;
    }
    let mode = args.next().unwrap_or_default();
    let fd = args.next().and_then(|fd| fd.to_str()?.parse().ok());
    let Some(fd): Option<RawFd> = fd else {
        return true;
    };
    // SAFETY: the program that started this one left the descriptor for it.
    let fd = unsafe {
        // A name `pkill rio` doesn't match.
        libc::prctl(libc::PR_SET_NAME, c"pty-holder".as_ptr());
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        OwnedFd::from_raw_fd(fd)
    };
    let holder = if mode == "--resume" {
        Holder::resume(fd)
    } else {
        let lock = PathBuf::from(args.next().unwrap_or_default());
        Ok(Holder::new(UnixListener::from(fd), lock))
    };
    if let Err(err) = holder.and_then(Holder::run) {
        eprintln!("session holder failed: {err}");
        std::process::exit(1);
    }
    true
}

/// Become the holder that `program` has. Returns only on failure.
fn exec_holder(program: &OwnedFd, mode: &str, fd: RawFd) -> io::Error {
    Command::new(format!("/proc/self/fd/{}", program.as_raw_fd()))
        .arg0("rio")
        .args([HOLD, mode, &fd.to_string()])
        .exec()
}

/// Held by whoever starts a holder or connects to one, and by a holder
/// about to exit.
struct Lock(#[allow(dead_code)] File);

impl Lock {
    fn flock(path: &Path, flags: i32) -> io::Result<Self> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        // SAFETY: locks an open file; closing it unlocks it.
        match unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | flags) } {
            0 => Ok(Self(file)),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn take(path: &Path) -> io::Result<Self> {
        Self::flock(path, 0)
    }

    fn try_take(path: &Path) -> io::Result<Self> {
        Self::flock(path, libc::LOCK_NB)
    }
}

pub struct Client {
    /// Where the socket and its lock are.
    directory: PathBuf,
    stream: Mutex<Option<UnixStream>>,
    /// Both ends of a pipe that closes with this process, which is how the
    /// holder knows that it is gone. Made for the first connection.
    lifeline: Mutex<Option<(OwnedFd, OwnedFd)>>,
}

fn unexpected(reply: Reply) -> io::Error {
    match reply {
        Reply::Failed(reason) => io::Error::other(reason),
        _ => io::Error::other("unexpected answer from the session holder"),
    }
}

fn request(
    stream: &UnixStream,
    request: &Request,
    fds: &[&dyn AsRawFd],
) -> io::Result<(Reply, Vec<OwnedFd>)> {
    protocol::send(stream, request, fds)?;
    protocol::receive(stream)?.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}

fn hello(socket: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
    let mut answer = request(&stream, &Request::Hello, &[])?.0;
    if matches!(answer, Reply::Hello { version } if version < protocol::VERSION) {
        let program = File::open("/proc/self/exe")?;
        answer = request(&stream, &Request::Upgrade, &[&program])?.0;
    }
    match answer {
        Reply::Hello { version } if version == protocol::VERSION => Ok(stream),
        Reply::Hello { version } => Err(io::Error::other(format!(
            "the session holder has version {version}, not {}",
            protocol::VERSION
        ))),
        other => Err(unexpected(other)),
    }
}

/// Start a holder on `listener`. It must not be in Rio's control group:
/// what started Rio, a systemd unit of the desktop's usually, kills all
/// of it when Rio ends.
fn start_holder(wrapper: &[&str], listener: UnixListener, lock: &Path) -> io::Result<()> {
    let program = format!("/proc/{}/exe", std::process::id());
    let fd = listener.as_raw_fd();
    let mut words: Vec<OsString> = wrapper.iter().map(Into::into).collect();
    words.push(program.into());
    words.extend([HOLD, "--listen", &fd.to_string()].map(Into::into));
    words.push(lock.into());

    let mut command = Command::new(&words[0]);
    command
        .args(&words[1..])
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only calls that are safe after a fork.
    unsafe {
        command.pre_exec(move || {
            // Fork once more, so that it is nobody's child to wait for.
            match libc::fork() {
                -1 => return Err(io::Error::last_os_error()),
                0 => {}
                _ => libc::_exit(0),
            }
            libc::setsid();
            libc::fcntl(fd, libc::F_SETFD, 0);
            Ok(())
        });
    }
    command.spawn()?.wait()?;
    Ok(())
}

/// A session of the holder's; dropping it ends it.
pub struct Session {
    id: u64,
    client: &'static Client,
}

impl Session {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Leave it to the next Rio.
    pub fn leave(self) {
        std::mem::forget(self);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if KEEP.load(Ordering::Relaxed) || std::thread::panicking() {
            return;
        }
        self.client.tell(&Request::Close { id: self.id }, &[]);
    }
}

/// A session's pty and where its terminal is saved.
pub struct Started {
    pub session: Session,
    pub pty: Pty,
    pub journal: Box<dyn Journal>,
    pub saved: Saved,
}

/// What a session's terminal is restored from.
#[derive(Default)]
pub struct Saved {
    pub snapshot: Option<Vec<u8>>,
    pub journal: Vec<u8>,
}

fn read_all(file: &mut File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl Client {
    fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            stream: Mutex::new(None),
            lifeline: Mutex::new(None),
        }
    }

    fn lifeline(&self) -> MutexGuard<'_, Option<(OwnedFd, OwnedFd)>> {
        self.lifeline.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Connect, or connect again and go on with the sessions this has.
    fn connect(&self) -> io::Result<UnixStream> {
        let stream = self.reach_holder()?;
        let mut lifeline = self.lifeline();
        let (read, _) = match &mut *lifeline {
            Some(pipe) => pipe,
            empty => empty.insert(pipe()?),
        };
        match request(&stream, &Request::Identify, &[&*read])?.0 {
            Reply::Hello { .. } => Ok(stream),
            other => Err(unexpected(other)),
        }
    }

    fn reach_holder(&self) -> io::Result<UnixStream> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)?;
        let lock_path = self.directory.join("sessions.lock");
        let socket = lock_path.with_extension("sock");
        let _lock = Lock::take(&lock_path)?;
        match hello(&socket) {
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            result => return result,
        }

        let scope = ["systemd-run", "--user", "--scope", "--collect", "--quiet"];
        let survivor = [&scope[..], &["--property=OOMPolicy=continue"]].concat();
        let mut result = Err(io::Error::other("not started"));
        for wrapper in [&survivor[..], &scope, &[]] {
            let _ = std::fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket)?;
            // A wrapper that fails closes the last copy of the listener,
            // and the connection with it.
            result =
                start_holder(wrapper, listener, &lock_path).and_then(|()| hello(&socket));
            match &result {
                Ok(_) => break,
                Err(err) => tracing::warn!("no session holder ({wrapper:?}): {err}"),
            }
        }
        result
    }

    fn stream(&self) -> MutexGuard<'_, Option<UnixStream>> {
        self.stream.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Send a message without an answer to the holder, if there ever was a
    /// connection to it. Whether it was sent.
    fn tell(&self, message: &Request, fds: &[&dyn AsRawFd]) -> bool {
        let mut stream = self.stream();
        if let Some(connected) = &*stream {
            match protocol::send(connected, message, fds) {
                Ok(()) => return true,
                Err(err) => tracing::error!("lost the session holder: {err}"),
            }
            *stream = None;
        }
        if self.lifeline().is_none() {
            return false;
        }
        let again = self.connect().and_then(|connected| {
            protocol::send(&connected, message, fds)?;
            Ok(connected)
        });
        match again {
            Ok(connected) => *stream = Some(connected),
            Err(err) => tracing::error!("no session holder: {err}"),
        }
        stream.is_some()
    }

    fn ask(
        &self,
        message: &Request,
        fds: &[&dyn AsRawFd],
    ) -> io::Result<(Reply, Vec<OwnedFd>)> {
        let mut stream = self.stream();
        let connected = match &mut *stream {
            Some(connected) => connected,
            empty => empty.insert(self.connect()?),
        };
        let result = request(connected, message, fds);
        if let Err(err) = &result {
            tracing::error!("lost the session holder: {err}");
            *stream = None;
        }
        result
    }

    /// Start a program in a session of its own.
    pub fn spawn(
        &'static self,
        command: ChildCommand,
        columns: u16,
        lines: u16,
        width: u16,
        height: u16,
    ) -> io::Result<Started> {
        tracing::info!("spawn {:?} {:?}", command.program, command.args);
        let (master, child) = open_pty(columns, lines, width, height)?;
        let message = Request::Spawn(command.into());
        let (reply, fds) = self.ask(&message, &[&master, &child])?;
        let Reply::Started { id, pid, .. } = reply else {
            return Err(unexpected(reply));
        };
        let session = Session { id, client: self };
        let [exit, journal] = <[OwnedFd; 2]>::try_from(fds)
            .map_err(|_| io::Error::other("descriptors are missing"))?;
        Ok(Started {
            session,
            pty: create_held_pty(master, pid, exit.into())?,
            journal: Box::new(MemoryJournal::new(self, id, journal.into(), 0)),
            saved: Saved::default(),
        })
    }

    /// Take the sessions nobody has, and how they were laid out.
    pub fn claim(&self) -> io::Result<(Vec<layout::Layout>, Vec<u64>)> {
        let (layouts, sessions) = match self.ask(&Request::Claim, &[])?.0 {
            Reply::Claimed { layouts, sessions } => (layouts, sessions),
            other => return Err(unexpected(other)),
        };
        let (exited, running): (Vec<_>, Vec<_>) =
            sessions.into_iter().partition(|session| session.exited);
        for session in exited {
            self.tell(&Request::Close { id: session.id }, &[]);
        }
        let layouts = layouts
            .iter()
            .filter_map(|layout| {
                serde_json::from_str(layout)
                    .inspect_err(|err| tracing::warn!("a layout is unreadable: {err}"))
                    .ok()
            })
            .collect();
        Ok((layouts, running.iter().map(|session| session.id).collect()))
    }

    /// Go on with a claimed session.
    pub fn attach(&'static self, id: u64) -> io::Result<Started> {
        let (reply, fds) = self.ask(&Request::Attach { id }, &[])?;
        let Reply::Started { pid, attempts, .. } = reply else {
            return Err(unexpected(reply));
        };
        let mut fds = fds.into_iter();
        let (Some(exit), Some(journal), Some(master)) =
            (fds.next(), fds.next(), fds.next())
        else {
            return Err(io::Error::other("descriptors are missing"));
        };
        let mut journal = File::from(journal);
        // Something in them may be what Rio keeps dying of. Leave it out
        // then, but don't discard it: a Rio with that fixed restores it.
        let mut saved = Saved::default();
        if attempts >= JOURNAL_ATTEMPTS {
            tracing::warn!("session {id} is not restored in full: Rio kept dying");
        }
        if attempts < JOURNAL_ATTEMPTS {
            saved.journal = read_all(&mut journal)?;
        }
        if attempts < SNAPSHOT_ATTEMPTS {
            let snapshot = fds.next().map(|fd| read_all(&mut fd.into()));
            saved.snapshot = snapshot.transpose()?;
        }
        let snapshot_len = saved.snapshot.as_ref().map_or(0, Vec::len);
        journal.seek(io::SeekFrom::End(0))?;
        let pty = create_held_pty(master, pid, exit.into())?;
        Ok(Started {
            // Only now: failing must not end it.
            session: Session { id, client: self },
            pty,
            journal: Box::new(MemoryJournal::new(self, id, journal, snapshot_len)),
            saved,
        })
    }

    pub fn set_layout(&self, layout: &layout::Layout) {
        if let Ok(layout) = serde_json::to_string(layout) {
            self.tell(&Request::SetLayout(layout), &[]);
        }
    }
}

/// A journal in a memory file the holder has too.
struct MemoryJournal {
    client: &'static Client,
    session: u64,
    file: File,
    len: u64,
    limit: u64,
    /// A record is written with one call, so being killed cuts it short
    /// as rarely as can be.
    record: Vec<u8>,
}

impl MemoryJournal {
    fn new(
        client: &'static Client,
        session: u64,
        file: File,
        snapshot_len: usize,
    ) -> Self {
        Self {
            client,
            session,
            len: file.metadata().map_or(0, |meta| meta.len()),
            file,
            limit: JOURNAL_LIMIT.max(2 * snapshot_len as u64),
            record: Vec::new(),
        }
    }

    fn try_replace(&mut self, snapshot: &[u8]) -> io::Result<()> {
        let mut saved = memory_file(c"rio-snapshot")?;
        saved.write_all(snapshot)?;
        let journal = memory_file(c"rio-journal")?;
        let id = self.session;
        let checkpoint = Request::Checkpoint { id };
        if !self.client.tell(&checkpoint, &[&saved, &journal]) {
            // The holder still has the old journal: go on with that.
            return Err(io::Error::other("the session holder is not there"));
        }
        *self = Self::new(self.client, id, journal, snapshot.len());
        Ok(())
    }
}

impl Journal for MemoryJournal {
    fn append(&mut self, kind: u8, payload: &[u8]) {
        self.record.clear();
        self.record
            .extend_from_slice(&record::header(kind, payload.len()));
        self.record.extend_from_slice(payload);
        match self.file.write_all(&self.record) {
            Ok(()) => self.len += self.record.len() as u64,
            Err(err) => tracing::error!("could not save a terminal's output: {err}"),
        }
    }

    fn wants_snapshot(&self, lossy: bool) -> bool {
        let limit = if lossy {
            self.limit.max(LOSSY_JOURNAL_LIMIT)
        } else {
            self.limit
        };
        self.len >= limit
    }

    fn replace(&mut self, snapshot: Vec<u8>) {
        if let Err(err) = self.try_replace(&snapshot) {
            tracing::error!("could not save a terminal: {err}");
            // Not again with the next byte.
            self.limit = self.limit.max(2 * self.len);
        }
    }
}

#[cfg(test)]
mod tests;
