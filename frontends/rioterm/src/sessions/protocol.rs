//! What Rio and the session holder say to each other, over a Unix stream
//! socket: a length, a JSON message, and the descriptors that go with it.
//!
//! The holder outlives the Rio that started it, so it may be older than
//! the Rio it talks to. `Hello` and `Upgrade` therefore never change;
//! anything else may, along with [`VERSION`].

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use teletypewriter::ChildCommand;

/// A Rio newer than the holder has it replaced by its own; see
/// [`Request::Upgrade`].
pub const VERSION: u32 = 2;

/// The most descriptors a message carries.
const MAX_FDS: usize = 4;
/// Far above any environment, well below what a stray writer could claim.
const MAX_LEN: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Answered by `Reply::Hello`.
    Hello,
    /// Go on as the program in the descriptor, sessions and all. Answered
    /// by that program with `Reply::Hello`.
    Upgrade,
    /// Say who the client is: the read end of a pipe whose other end closes
    /// only with the Rio process. Its sessions stay its own until then, and
    /// a new connection with the same pipe goes on with them. Answered by
    /// `Reply::Hello`.
    Identify,
    /// Start a program on a pty: its master and its other side. Answered
    /// by `Reply::Started` with the exit pipe and the journal.
    Spawn(Command),
    /// Replace a session's snapshot and journal by these. Not answered.
    Checkpoint { id: u64 },
    /// How the client's sessions are laid out, for whoever claims them
    /// after it. Not answered.
    SetLayout(String),
    /// End a session and its program. Not answered.
    Close { id: u64 },
    /// Take over every session whose client is gone. Answered by
    /// `Reply::Claimed`.
    Claim,
    /// The descriptors of a claimed session. Answered by `Reply::Started`
    /// with the exit pipe, the journal, the master and, if there is one,
    /// the snapshot.
    Attach { id: u64 },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Hello {
        version: u32,
    },
    Started {
        id: u64,
        pid: i32,
        /// How often the session was attached to without its client
        /// getting as far as setting a layout.
        attempts: u32,
    },
    Claimed {
        layouts: Vec<String>,
        sessions: Vec<Claimed>,
    },
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claimed {
    pub id: u64,
    /// The program ended; what it printed is still there.
    pub exited: bool,
}

/// A [`ChildCommand`] as bytes: none of it has to be UTF-8.
#[derive(Debug, Serialize, Deserialize)]
pub struct Command {
    program: Vec<u8>,
    args: Vec<Vec<u8>>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    working_directory: Option<Vec<u8>>,
}

impl From<ChildCommand> for Command {
    fn from(command: ChildCommand) -> Self {
        let env = command.env.into_iter();
        Self {
            program: command.program.into_vec(),
            args: command.args.into_iter().map(OsString::into_vec).collect(),
            env: env.map(|(k, v)| (k.into_vec(), v.into_vec())).collect(),
            working_directory: command
                .working_directory
                .map(|dir| dir.as_os_str().as_bytes().to_vec()),
        }
    }
}

impl From<Command> for ChildCommand {
    fn from(command: Command) -> Self {
        let string = OsString::from_vec;
        let env = command.env.into_iter();
        Self {
            program: string(command.program),
            args: command.args.into_iter().map(string).collect(),
            env: env.map(|(k, v)| (string(k), string(v))).collect(),
            working_directory: command.working_directory.map(|dir| string(dir).into()),
        }
    }
}

/// Room for the control message of [`MAX_FDS`] descriptors, aligned for
/// its header.
#[repr(C, align(8))]
struct Control([u8; 64]);

const fn fds_len(count: usize) -> u32 {
    (count * std::mem::size_of::<RawFd>()) as u32
}

const _: () = assert!(unsafe { libc::CMSG_SPACE(fds_len(MAX_FDS)) } as usize <= 64);

pub fn send<T: Serialize>(
    mut stream: &UnixStream,
    message: &T,
    fds: &[&dyn AsRawFd],
) -> io::Result<()> {
    assert!(fds.len() <= MAX_FDS);
    let mut bytes = vec![0; 4];
    serde_json::to_writer(&mut bytes, message)?;
    let len = (bytes.len() - 4) as u32;
    bytes[..4].copy_from_slice(&len.to_le_bytes());

    let mut control = Control([0; 64]);
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: every pointer in `header` is to a local that outlives the
    // calls, and `Control` has room for the descriptors (checked above).
    let sent = unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &mut iov;
        header.msg_iovlen = 1;
        if !fds.is_empty() {
            header.msg_control = control.0.as_mut_ptr().cast();
            header.msg_controllen = libc::CMSG_SPACE(fds_len(fds.len())) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_len(fds.len())) as _;
            let data: *mut RawFd = libc::CMSG_DATA(cmsg).cast();
            for (i, fd) in fds.iter().enumerate() {
                data.add(i).write_unaligned(fd.as_raw_fd());
            }
        }
        loop {
            let sent = libc::sendmsg(stream.as_raw_fd(), &header, libc::MSG_NOSIGNAL);
            if sent >= 0 {
                break sent as usize;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    };
    // The descriptors went with the first byte.
    stream.write_all(&bytes[sent..])
}

/// `None` when the other side is gone.
pub fn receive<T: DeserializeOwned>(
    mut stream: &UnixStream,
) -> io::Result<Option<(T, Vec<OwnedFd>)>> {
    let mut len = [0; 4];
    let mut control = Control([0; 64]);
    let mut iov = libc::iovec {
        iov_base: len.as_mut_ptr().cast(),
        iov_len: len.len(),
    };
    let mut fds = Vec::new();
    // SAFETY: as in `send`; the descriptors received are owned by nobody
    // else.
    let got = unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &mut iov;
        header.msg_iovlen = 1;
        header.msg_control = control.0.as_mut_ptr().cast();
        header.msg_controllen = control.0.len() as _;
        let flags = libc::MSG_CMSG_CLOEXEC;
        let got = loop {
            let got = libc::recvmsg(stream.as_raw_fd(), &mut header, flags);
            if got >= 0 {
                break got as usize;
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::ConnectionReset => return Ok(None),
                _ => return Err(err),
            }
        };
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == libc::SCM_RIGHTS
            {
                let bytes = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data: *const RawFd = libc::CMSG_DATA(cmsg).cast();
                for i in 0..bytes / std::mem::size_of::<RawFd>() {
                    let fd = data.add(i).read_unaligned();
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
        got
    };
    if got == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut len[got..])?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_LEN {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    Ok(Some((serde_json::from_slice(&bytes)?, fds)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn messages_carry_their_descriptors() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut read, write) = UnixStream::pair().unwrap();
        let big = "x".repeat(1024 * 1024);
        let layout = big.clone();
        let sender = std::thread::spawn(move || {
            send(&a, &Request::Checkpoint { id: 7 }, &[&write]).unwrap();
            drop(write);
            send(&a, &Request::SetLayout(layout), &[]).unwrap();
        });

        let (message, fds) = receive::<Request>(&b).unwrap().unwrap();
        assert!(matches!(message, Request::Checkpoint { id: 7 }));
        let [fd] = <[OwnedFd; 1]>::try_from(fds).unwrap();
        File::from(fd).write_all(b"hi").unwrap();
        let mut text = String::new();
        read.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hi");

        let (message, fds) = receive::<Request>(&b).unwrap().unwrap();
        assert!(matches!(message, Request::SetLayout(layout) if layout == big));
        assert!(fds.is_empty());
        sender.join().unwrap();
        assert!(receive::<Request>(&b).unwrap().is_none());
    }
}
