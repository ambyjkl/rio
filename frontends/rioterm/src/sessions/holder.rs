//! The session holder: a small process that owns the ptys of Rio's
//! terminals and the programs on them, so that both outlive Rio.
//!
//! It understands nothing of what the programs print. While a Rio is
//! connected it only holds: Rio reads the ptys itself and keeps each
//! session's saved state, a snapshot and a journal, in memory files the
//! holder has too. Once a Rio has ended, however that happened, the holder
//! reads its ptys in its place and appends the output to the
//! journals, until another Rio claims the sessions.

use super::protocol::{self, Claimed, Reply, Request};
use rio_backend::crosswords::snapshot::record;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};
use teletypewriter::ChildCommand;

/// Between the hangup and the kill of a closed session's program, as when
/// Rio has no holder.
const HANGUP_GRACE: Duration = Duration::from_secs(1);
/// A client that stops in the middle of a message must not stop the
/// holder for good.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);
/// A journal nobody replaces by a snapshot stops growing here. Programs
/// then wait for a Rio to read them, as they do for a slow terminal.
const MAX_DETACHED_JOURNAL: u64 = 256 * 1024 * 1024;

/// A descriptor that keeps its number when the holder is replaced by
/// another program, see [`Holder::upgrade`].
struct Fd(OwnedFd);

impl Serialize for Fd {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_raw_fd().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Fd {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fd = RawFd::deserialize(deserializer)?;
        set_inherited(fd, false);
        // SAFETY: only read from the state an earlier program of this
        // process left, which names each descriptor once.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }
}

impl AsRawFd for Fd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl<T: Into<OwnedFd>> From<T> for Fd {
    fn from(fd: T) -> Self {
        Self(fd.into())
    }
}

fn set_inherited(fd: RawFd, inherited: bool) {
    let flags = if inherited { 0 } else { libc::FD_CLOEXEC };
    // SAFETY: sets a flag of a descriptor.
    unsafe { libc::fcntl(fd, libc::F_SETFD, flags) };
}

#[derive(Serialize, Deserialize)]
struct Client {
    id: u64,
    /// `None` while a Rio that is still running has lost its connection.
    stream: Option<Fd>,
    /// See [`Request::Identify`].
    #[serde(default)]
    lifeline: Option<Fd>,
    layout: Option<String>,
    /// The layouts it claimed: left for the next one if it is gone before
    /// it has set its own.
    claimed: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Session {
    id: u64,
    pid: i32,
    master: Fd,
    /// Both ends of the pipe the wait status goes to: whichever Rio has
    /// the session when it reads.
    exit: (Fd, Fd),
    status: Option<i32>,
    /// The client that has it, or `None` for one that is to be claimed.
    client: Option<u64>,
    journal: Fd,
    snapshot: Option<Fd>,
    attempts: u32,
    /// Its pty has nothing more to read.
    drained: bool,
    #[serde(skip)]
    process: Option<OwnedFd>,
    #[serde(skip)]
    kill_at: Option<Instant>,
    /// To remove, once its program has ended.
    closed: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Holder {
    listener: Fd,
    /// The file of [`super::Lock`], taken to go away only while no Rio
    /// is connecting.
    lock_path: std::path::PathBuf,
    clients: Vec<Client>,
    sessions: Vec<Session>,
    /// Layouts of clients that are gone.
    layouts: Vec<String>,
    last_id: u64,
    /// The client that asked for the upgrade in progress.
    upgraded_by: Option<u64>,
}

fn poll_fd(fd: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

fn file(fd: &Fd) -> io::Result<File> {
    Ok(File::from(fd.0.try_clone()?))
}

fn pidfd(pid: i32) -> io::Result<OwnedFd> {
    // SAFETY: a new descriptor or -1; pidfds are close-on-exec.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// What two descriptors of the same pipe have in common.
fn inode(fd: &OwnedFd) -> io::Result<(u64, u64)> {
    let meta = File::from(fd.try_clone()?).metadata()?;
    Ok((meta.dev(), meta.ino()))
}

pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for both ends.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let [read, write] = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    Ok((read, write))
}

/// A file in memory that is gone with its last descriptor.
pub fn memory_file(name: &std::ffi::CStr) -> io::Result<File> {
    // SAFETY: a new descriptor or -1.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Rio may still name sessions of a holder that is gone, so no two
/// holders give out the same ids.
fn first_id() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |now| now.as_nanos() as u64)
}

impl Session {
    fn signal(&self, signal: i32) {
        // SAFETY: not reaped yet, so the pid is still its, and it leads
        // the process group it was started in.
        if self.status.is_none() {
            unsafe { libc::killpg(self.pid, signal) };
        }
    }

    fn reap(&mut self) {
        if self.status.is_some() {
            return;
        }
        let mut status = 0;
        // SAFETY: waits for a child of ours.
        let got = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
        if got == 0 {
            return;
        }
        self.status = Some(status);
        self.process = None;
        if let Ok(mut pipe) = file(&self.exit.1) {
            let _ = pipe.write_all(&status.to_ne_bytes());
        }
    }

    /// A Rio killed while it wrote a record leaves it short: make that
    /// the record's length, so what follows can be read.
    fn mend_journal(&self) -> io::Result<()> {
        let mut journal = file(&self.journal)?;
        let end = journal.metadata()?.len();
        let mut at = 0;
        while at < end {
            let mut header = [0; record::HEADER];
            if end - at < header.len() as u64 {
                journal.set_len(at)?;
                break;
            }
            journal.read_exact_at(&mut header, at)?;
            let len = u32::from_le_bytes(header[1..].try_into().unwrap()) as u64;
            let start = at + header.len() as u64;
            if start + len > end {
                // Cut-short output is output; a cut-short resize is not a
                // resize, and is skipped when read.
                let header = record::header(header[0], (end - start) as usize);
                journal.write_all_at(&header, at)?;
                break;
            }
            at = start + len;
        }
        // The offset is shared with whoever appends next.
        journal.seek(SeekFrom::End(0))?;
        Ok(())
    }

    /// Read the pty in place of a Rio.
    fn drain(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let got = match file(&self.master)?.read(&mut buf[record::HEADER..]) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => return Ok(()),
            // The other side is closed.
            Ok(0) | Err(_) => {
                self.drained = true;
                return Ok(());
            }
            Ok(got) => got,
        };
        let header = record::header(record::DETACHED, got);
        buf[..record::HEADER].copy_from_slice(&header);
        file(&self.journal)?.write_all(&buf[..record::HEADER + got])
    }

    fn is_full(&self) -> bool {
        file(&self.journal)
            .and_then(|journal| journal.metadata())
            .is_ok_and(|meta| meta.len() >= MAX_DETACHED_JOURNAL)
    }
}

impl Holder {
    pub fn new(listener: UnixListener, lock_path: std::path::PathBuf) -> Self {
        Self {
            listener: listener.into(),
            lock_path,
            clients: Vec::new(),
            sessions: Vec::new(),
            layouts: Vec::new(),
            last_id: first_id(),
            upgraded_by: None,
        }
    }

    /// Hold until there is nothing to hold and nobody to hold for.
    pub fn run(mut self) -> io::Result<()> {
        for session in &mut self.sessions {
            session.process = pidfd(session.pid).ok();
            session.kill_at = session.closed.then(|| Instant::now() + HANGUP_GRACE);
        }
        if let Some(id) = self.upgraded_by.take() {
            self.reply(
                id,
                &Reply::Hello {
                    version: protocol::VERSION,
                },
                &[],
            );
        }
        let mut buf = vec![0; 64 * 1024];
        loop {
            if self.clients.is_empty() && self.sessions.is_empty() && self.retire() {
                return Ok(());
            }
            self.turn(&mut buf)?;
        }
    }

    /// Remove the socket, unless a Rio is about to connect to it.
    fn retire(&self) -> bool {
        let Ok(_lock) = super::Lock::try_take(&self.lock_path) else {
            return false;
        };
        let mut waiting = poll_fd(&self.listener);
        // SAFETY: polls one descriptor, without waiting.
        if unsafe { libc::poll(&mut waiting, 1, 0) } != 0 {
            return false;
        }
        let _ = std::fs::remove_file(self.lock_path.with_extension("sock"));
        true
    }

    /// Wait for something to happen and deal with it.
    fn turn(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let mut fds = vec![poll_fd(&self.listener)];
        // What a Rio said last is read before its end is looked at.
        fds.extend(self.clients.iter().map(|client| {
            let fd = client.stream.as_ref().or(client.lifeline.as_ref());
            fd.map_or(
                libc::pollfd {
                    fd: -1,
                    events: 0,
                    revents: 0,
                },
                poll_fd,
            )
        }));
        let clients = fds.len();
        let mut ptys = Vec::new();
        for session in &self.sessions {
            fds.extend(session.process.as_ref().map(poll_fd));
            if session.client.is_none() && !session.drained && !session.is_full() {
                ptys.push((session.id, fds.len()));
                fds.push(poll_fd(&session.master));
            }
        }

        let kill_at = self.sessions.iter().filter_map(|session| session.kill_at);
        let mut timeout = match kill_at.min() {
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                left.as_millis() as i32 + 1
            }
            None => -1,
        };
        if self.clients.is_empty() && self.sessions.is_empty() {
            // Not retired because a Rio is connecting: look again soon.
            timeout = 100;
        }
        // SAFETY: `fds` is a slice of its length.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            return match err.kind() {
                io::ErrorKind::Interrupted => Ok(()),
                _ => Err(err),
            };
        }

        for (id, index) in ptys {
            if fds[index].revents != 0 {
                let mut sessions = self.sessions.iter_mut();
                if let Some(session) = sessions.find(|session| session.id == id) {
                    if session.drain(buf).is_err() {
                        session.drained = true;
                    }
                }
            }
        }

        let now = Instant::now();
        for session in &mut self.sessions {
            session.reap();
            if session.kill_at.is_some_and(|at| at <= now) {
                session.kill_at = None;
                session.signal(libc::SIGKILL);
            }
        }
        self.sessions
            .retain(|session| !session.closed || session.status.is_none());

        let ready: Vec<u64> = std::iter::zip(&self.clients, &fds[1..clients])
            .filter(|(_, fd)| fd.revents != 0)
            .map(|(client, _)| client.id)
            .collect();
        for id in ready {
            self.serve(id);
        }
        if fds[0].revents != 0 {
            self.accept();
        }
        Ok(())
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn accept(&mut self) {
        let Ok(listener) = self.listener.0.try_clone() else {
            return;
        };
        if let Ok((stream, _)) = UnixListener::from(listener).accept() {
            let _ = stream.set_read_timeout(Some(CLIENT_TIMEOUT));
            let _ = stream.set_write_timeout(Some(CLIENT_TIMEOUT));
            let client = Client {
                id: self.next_id(),
                stream: Some(stream.into()),
                lifeline: None,
                layout: None,
                claimed: Vec::new(),
            };
            self.clients.push(client);
        }
    }

    fn stream(&self, client: u64) -> Option<UnixStream> {
        let client = self.clients.iter().find(|c| c.id == client)?;
        let stream = client.stream.as_ref()?;
        stream.0.try_clone().ok().map(UnixStream::from)
    }

    fn reply(&mut self, client: u64, reply: &Reply, fds: &[&dyn AsRawFd]) {
        if let Some(stream) = self.stream(client) {
            let _ = protocol::send(&stream, reply, fds);
        }
    }

    /// Read one message of a client's, or find that it is gone.
    fn serve(&mut self, client: u64) {
        let message = match self.stream(client) {
            Some(stream) => protocol::receive(&stream),
            // Its lifeline is what was ready.
            None => return self.release(client),
        };
        match message {
            Ok(Some((request, fds))) => {
                if let Err(err) = self.handle(client, request, fds) {
                    self.reply(client, &Reply::Failed(err.to_string()), &[]);
                }
            }
            Ok(None) | Err(_) => self.disconnect(client),
        }
    }

    /// A lost connection doesn't mean that Rio is gone: only its lifeline
    /// tells, and another Rio must not get its sessions before that.
    fn disconnect(&mut self, id: u64) {
        match self.clients.iter_mut().find(|client| client.id == id) {
            Some(client) if client.lifeline.is_some() => client.stream = None,
            _ => self.release(id),
        }
    }

    /// Have `lifeline` tell whether the client is there. Returns the id it
    /// goes by: its earlier one, if it has only connected again.
    fn identify(&mut self, id: u64, lifeline: OwnedFd) -> io::Result<u64> {
        let pipe = inode(&lifeline)?;
        let earlier = self.clients.iter().find(|client| {
            let known = client.lifeline.as_ref();
            client.id != id
                && known.is_some_and(|fd| inode(&fd.0).is_ok_and(|i| i == pipe))
        });
        let Some(earlier) = earlier.map(|client| client.id) else {
            if let Some(client) = self.clients.iter_mut().find(|c| c.id == id) {
                client.lifeline = Some(lifeline.into());
            }
            return Ok(id);
        };
        // It has closed that connection, but may have said something first.
        while self.stream(earlier).is_some() {
            self.serve(earlier);
        }
        if let Some(index) = self.clients.iter().position(|client| client.id == id) {
            let stream = self.clients.remove(index).stream;
            if let Some(client) = self.clients.iter_mut().find(|c| c.id == earlier) {
                client.stream = stream;
            }
        }
        Ok(earlier)
    }

    /// Leave a client's sessions to the next one.
    fn release(&mut self, id: u64) {
        let Some(index) = self.clients.iter().position(|client| client.id == id) else {
            return;
        };
        let client = self.clients.remove(index);
        let mut left = false;
        for session in &mut self.sessions {
            if session.client == Some(id) {
                session.client = None;
                let _ = session.mend_journal();
                left |= !session.closed;
            }
        }
        if left {
            self.layouts.extend(client.layout);
            self.layouts.extend(client.claimed);
        }
    }

    fn session(&mut self, client: u64, id: u64) -> io::Result<&mut Session> {
        self.sessions
            .iter_mut()
            .find(|session| session.id == id && session.client == Some(client))
            .ok_or_else(|| io::Error::other("no such session"))
    }

    fn handle(
        &mut self,
        client: u64,
        request: Request,
        fds: Vec<OwnedFd>,
    ) -> io::Result<()> {
        let missing = |_| io::Error::other("descriptors are missing");
        match request {
            Request::Hello => {
                let version = protocol::VERSION;
                self.reply(client, &Reply::Hello { version }, &[]);
            }
            Request::Identify => {
                let [lifeline] = <[OwnedFd; 1]>::try_from(fds).map_err(missing)?;
                let client = self.identify(client, lifeline)?;
                let version = protocol::VERSION;
                self.reply(client, &Reply::Hello { version }, &[]);
            }
            Request::Upgrade => {
                let [program] = <[OwnedFd; 1]>::try_from(fds).map_err(missing)?;
                self.upgraded_by = Some(client);
                let err = self.upgrade(program);
                self.upgraded_by = None;
                return Err(err);
            }
            Request::Spawn(command) => {
                let [master, child] = <[OwnedFd; 2]>::try_from(fds).map_err(missing)?;
                let (read, write) = pipe()?;
                let exit = (read.into(), write.into());
                let journal = memory_file(c"rio-journal")?;
                let process = ChildCommand::from(command).spawn(child)?;
                // Reaped by pid, as programs started before an upgrade are.
                let pid = process.id() as i32;
                let session = Session {
                    id: self.next_id(),
                    pid,
                    master: master.into(),
                    exit,
                    status: None,
                    client: Some(client),
                    journal: journal.into(),
                    snapshot: None,
                    attempts: 0,
                    drained: false,
                    process: pidfd(pid).ok(),
                    kill_at: None,
                    closed: false,
                };
                let id = session.id;
                self.sessions.push(session);
                if let Err(err) = self.start(client, id, false) {
                    // Rio has given up on it and will never show it.
                    self.close(client, id);
                    return Err(err);
                }
            }
            Request::Checkpoint { id } => {
                let [snapshot, journal] =
                    <[OwnedFd; 2]>::try_from(fds).map_err(missing)?;
                // Nobody waits for an answer, so nobody gets an error.
                if let Ok(session) = self.session(client, id) {
                    session.snapshot = Some(snapshot.into());
                    session.journal = journal.into();
                }
            }
            Request::SetLayout(layout) => {
                for session in &mut self.sessions {
                    if session.client == Some(client) {
                        session.attempts = 0;
                    }
                }
                if let Some(client) = self.clients.iter_mut().find(|c| c.id == client) {
                    client.layout = Some(layout);
                    client.claimed.clear();
                }
            }
            Request::Close { id } => self.close(client, id),
            Request::Claim => {
                let mut sessions = Vec::new();
                for session in &mut self.sessions {
                    if session.client.is_none() && !session.closed {
                        session.client = Some(client);
                        sessions.push(Claimed {
                            id: session.id,
                            exited: session.status.is_some(),
                        });
                    }
                }
                let layouts = std::mem::take(&mut self.layouts);
                if let Some(client) = self.clients.iter_mut().find(|c| c.id == client) {
                    client.claimed.extend_from_slice(&layouts);
                }
                self.reply(client, &Reply::Claimed { layouts, sessions }, &[]);
            }
            Request::Attach { id } => {
                self.session(client, id)?;
                self.start(client, id, true)?;
            }
        }
        Ok(())
    }

    fn close(&mut self, client: u64, id: u64) {
        if let Ok(session) = self.session(client, id) {
            session.closed = true;
            session.signal(libc::SIGHUP);
            session.kill_at = Some(Instant::now() + HANGUP_GRACE);
        }
    }

    /// Hand a session's descriptors to the client that has it.
    fn start(&mut self, client: u64, id: u64, attach: bool) -> io::Result<()> {
        let stream = self
            .stream(client)
            .ok_or_else(|| io::Error::other("no such client"))?;
        let session = self.session(client, id)?;
        let reply = Reply::Started {
            id,
            pid: session.pid,
            attempts: session.attempts,
        };
        let mut fds: Vec<&dyn AsRawFd> = vec![&session.exit.0, &session.journal];
        if attach {
            fds.push(&session.master);
            if let Some(snapshot) = &session.snapshot {
                fds.push(snapshot);
            }
        }
        protocol::send(&stream, &reply, &fds)?;
        session.attempts += attach as u32;
        Ok(())
    }

    /// Go on as `program` in this same process, so the sessions' programs
    /// stay its children. Returns only when that fails.
    fn upgrade(&mut self, program: OwnedFd) -> io::Error {
        let state = match memory_file(c"rio-holder").and_then(|mut state| {
            serde_json::to_writer(&mut state, self)?;
            state.rewind()?;
            Ok(state)
        }) {
            Ok(state) => state,
            Err(err) => return err,
        };
        let mut kept = vec![self.listener.as_raw_fd(), state.as_raw_fd()];
        for client in &self.clients {
            let fds = [&client.stream, &client.lifeline];
            kept.extend(fds.into_iter().flatten().map(|fd| fd.as_raw_fd()));
        }
        for session in &self.sessions {
            let (read, write) = &session.exit;
            kept.extend(
                [&session.master, read, write, &session.journal].map(|f| f.as_raw_fd()),
            );
            kept.extend(session.snapshot.as_ref().map(|f| f.as_raw_fd()));
        }
        for fd in &kept {
            set_inherited(*fd, true);
        }
        let err = super::exec_holder(&program, "--resume", state.as_raw_fd());
        for fd in &kept {
            set_inherited(*fd, false);
        }
        err
    }

    /// The holder an [`Self::upgrade`] left the state of in `state`.
    pub fn resume(state: OwnedFd) -> io::Result<Self> {
        Ok(serde_json::from_reader(io::BufReader::new(File::from(
            state,
        )))?)
    }
}
