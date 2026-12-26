use super::layout::{Layout, Tab, Window};
use super::*;
use rio_backend::ansi::CursorShape;
use rio_backend::crosswords::pos::{Column, Line};
use rio_backend::crosswords::snapshot::{restore, RestoreListener, Restored};
use rio_backend::crosswords::{Crosswords, CrosswordsSize};
use rio_backend::event::{VoidListener, WindowId};
use std::time::Instant;
use teletypewriter::{ChildCommand, ProcessReadWrite};

/// A directory with a holder on its socket, run by a thread.
struct Place {
    directory: PathBuf,
    /// Keeps the holder around until [`Self::end`].
    connection: Option<UnixStream>,
    holder: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl Place {
    fn new(name: &str) -> Self {
        let name = format!("rio-sessions-{}-{name}", std::process::id());
        let directory = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let listener = UnixListener::bind(directory.join("sessions.sock")).unwrap();
        let holder = Holder::new(listener, directory.join("sessions.lock"));
        let connection = UnixStream::connect(directory.join("sessions.sock"));
        let holder = std::thread::spawn(move || holder.run());
        Self {
            directory,
            connection: Some(connection.unwrap()),
            holder: Some(holder),
        }
    }

    fn client(&self) -> &'static Client {
        Box::leak(Box::new(Client::new(self.directory.clone())))
    }

    /// Wait for the holder to have nothing left to do.
    fn end(mut self) {
        self.connection = None;
        self.holder.take().unwrap().join().unwrap().unwrap();
        assert!(!self.directory.join("sessions.sock").exists());
        std::fs::remove_dir_all(&self.directory).unwrap();
    }
}

fn die(client: &Client) {
    *client.stream() = None;
    *client.lifeline() = None;
}

fn wait<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "waited: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn shell(script: &str) -> ChildCommand {
    let args = vec!["-c".into(), script.into()];
    ChildCommand::new(Some("/bin/sh"), args, &None, None)
}

fn start(client: &'static Client, script: &str) -> Started {
    client.spawn(shell(script), 20, 5, 200, 100).unwrap()
}

fn terminal() -> Crosswords<RestoreListener> {
    let listener = RestoreListener::default();
    let id = WindowId::from(0);
    let size = CrosswordsSize::new(20, 5);
    Crosswords::new(size, CursorShape::Block, listener, id, 1, 1000)
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn pid(started: &Started) -> i32 {
    *started.pty.child.pid
}

fn read_until(started: &mut Started, what: &str) {
    let mut text = Vec::new();
    wait(what, || {
        let mut buf = [0; 1024];
        if let Ok(got) = started.pty.reader().read(&mut buf) {
            started.journal.append(record::OUTPUT, &buf[..got]);
            text.extend_from_slice(&buf[..got]);
        }
        String::from_utf8_lossy(&text).contains(what).then_some(())
    });
}

fn lines(saved: &Saved) -> Vec<String> {
    let Restored { terminal, .. } = restore(
        self::terminal(),
        saved.snapshot.as_deref(),
        &saved.journal,
        VoidListener {},
    );
    let first = -(terminal.history_size() as i32);
    (first..5)
        .map(|line| {
            let row = &terminal.grid[Line(line)];
            let text: String = (0..20).map(|column| row[Column(column)].c()).collect();
            text.replace('\0', " ").trim_end().to_string()
        })
        .collect()
}

/// Claim what a client left, once the holder knows that it is gone.
fn claim(client: &'static Client) -> (Vec<Layout>, Vec<u64>) {
    wait("a session to claim", || {
        let claimed = client.claim().unwrap();
        (!claimed.1.is_empty()).then_some(claimed)
    })
}

#[test]
fn a_session_goes_on_without_its_client() {
    let place = Place::new("goes-on");
    let first = place.client();
    let mut started = start(first, "echo before; read x; echo got $x; read y");
    let (id, pid) = (started.session.id(), pid(&started));
    read_until(&mut started, "before");
    let layout = Layout {
        windows: vec![Window {
            tabs: vec![Tab::of(id)],
            ..Default::default()
        }],
    };
    first.set_layout(&layout);
    // Read by nobody before the client is gone.
    started.pty.writer().write_all(b"it\n").unwrap();
    started.session.leave();
    die(first);

    let second = place.client();
    let (layouts, sessions) = claim(second);
    assert_eq!((layouts, sessions), (vec![layout.clone()], vec![id]));
    // A client that dies before it has set a layout leaves the old one.
    die(second);

    let third = place.client();
    let (layouts, sessions) = claim(third);
    assert_eq!((layouts, sessions), (vec![layout], vec![id]));
    let mut again = third.attach(id).unwrap();
    assert_eq!(*again.pty.child.pid, pid);
    assert!(alive(pid));
    let saved = std::mem::take(&mut again.saved);
    let mut text = lines(&saved);
    if !text.iter().any(|line| line == "got it") {
        again.saved.journal = saved.journal;
        read_until(&mut again, "got it");
        text = lines(&again.saved);
    }
    assert_eq!(text[0], "before");

    drop(again.session);
    wait("the program to end", || (!alive(pid)).then_some(()));
    die(third);
    place.end();
}

#[test]
fn a_running_rio_keeps_its_sessions_when_it_loses_its_connection() {
    let place = Place::new("lost-connection");
    let first = place.client();
    let kept = start(first, "read x");
    let closed = start(first, "read x");
    let (id, kept_pid, closed_pid) = (kept.session.id(), pid(&kept), pid(&closed));
    *first.stream() = None;

    let second = place.client();
    for _ in 0..20 {
        assert!(second.claim().unwrap().1.is_empty());
        std::thread::sleep(Duration::from_millis(5));
    }
    // Closing works without a connection too, and closes only that.
    drop(closed);
    wait("the program to end", || (!alive(closed_pid)).then_some(()));
    assert!(alive(kept_pid));
    let new = start(first, "read x");
    assert!(second.claim().unwrap().1.is_empty());

    let new_id = new.session.id();
    kept.session.leave();
    new.session.leave();
    // Gone while not connected.
    *first.stream() = None;
    die(first);
    assert_eq!(claim(second).1, [id, new_id]);
    drop(second.attach(id).unwrap());
    drop(second.attach(new_id).unwrap());
    die(second);
    place.end();
}

#[test]
fn what_was_said_before_a_connection_was_lost_counts() {
    let place = Place::new("last-words");
    let client = place.client();
    let started = start(client, "read x");
    let pid = pid(&started);
    drop(started);
    *client.stream() = None;
    assert!(client.claim().unwrap().1.is_empty());
    wait("the program to end", || (!alive(pid)).then_some(()));
    die(client);
    place.end();
}

#[test]
fn closing_kills_a_program_that_ignores_the_hangup() {
    let place = Place::new("closing");
    let client = place.client();
    let mut started = start(client, "trap '' HUP; echo ready; while :; do read x; done");
    read_until(&mut started, "ready");
    let pid = pid(&started);
    drop(started);
    wait("the program to end", || (!alive(pid)).then_some(()));
    assert!(client.claim().unwrap().1.is_empty());
    die(client);
    place.end();
}

#[test]
fn a_checkpoint_replaces_the_journal() {
    let place = Place::new("checkpoint");
    let first = place.client();
    let mut started = start(first, "echo gone; read x; echo later; read y");
    read_until(&mut started, "gone");
    let mut terminal = self::terminal();
    let mut parser = rio_backend::performer::handler::Processor::default();
    parser.advance(&mut terminal, b"snapshot\r\n");
    started.journal.replace(terminal.snapshot());
    started.journal.append(record::OUTPUT, b"journal\r\n");
    started.session.leave();
    die(first);

    let second = place.client();
    let id = claim(second).1[0];
    let again = second.attach(id).unwrap();
    assert_eq!(lines(&again.saved)[..3], ["snapshot", "journal", ""]);
    drop(again);
    die(second);
    place.end();
}

#[test]
fn what_rio_kept_dying_of_is_left_out_but_not_lost() {
    let place = Place::new("kept-dying");
    let first = place.client();
    let mut started = start(first, "echo kept; read x");
    read_until(&mut started, "kept");
    started.session.leave();
    die(first);

    let attempt = |settled: bool| {
        let client = place.client();
        let id = claim(client).1[0];
        let again = client.attach(id).unwrap();
        if settled {
            client.set_layout(&Layout::default());
        }
        let found = lines(&again.saved).iter().any(|line| line == "kept");
        again.session.leave();
        die(client);
        found
    };
    for _ in 0..JOURNAL_ATTEMPTS {
        assert!(attempt(false));
    }
    assert!(!attempt(false));
    assert!(!attempt(true));
    assert!(attempt(true));

    let last = place.client();
    let id = claim(last).1[0];
    drop(last.attach(id).unwrap());
    die(last);
    place.end();
}

#[test]
fn a_record_cut_short_does_not_hide_what_follows() {
    let place = Place::new("cut-short");
    let first = place.client();
    let mut started = start(first, "echo a; read x; read y; echo b; read z");
    read_until(&mut started, "a");
    let mut file = {
        // The journal's file, written to as a killed Rio would leave it.
        let id = started.session.id();
        let (_, fds) = first.ask(&Request::Attach { id }, &[]).unwrap();
        File::from(fds.into_iter().nth(1).unwrap())
    };
    file.write_all(&record::header(record::OUTPUT, 100))
        .unwrap();
    file.write_all(b"cut").unwrap();
    started.pty.writer().write_all(b"1\n2\n").unwrap();
    started.session.leave();
    die(first);

    let second = place.client();
    let id = claim(second).1[0];
    let again = wait("the output to be drained", || {
        let again = second.attach(id).unwrap();
        let found = lines(&again.saved).iter().any(|line| line.ends_with('b'));
        if !found {
            again.session.leave();
            // Give it back, for the holder to read.
            die(second);
            claim(second);
            return None;
        }
        Some(again)
    });
    assert!(lines(&again.saved).iter().any(|line| line.contains("cut")));
    drop(again);
    die(second);
    place.end();
}

#[test]
fn sessions_that_ended_meanwhile_are_not_restored() {
    let place = Place::new("ended");
    let first = place.client();
    let started = start(first, "read x");
    let pid = pid(&started);
    started.session.leave();
    die(first);
    unsafe { libc::kill(pid, libc::SIGKILL) };
    wait("the program to end", || (!alive(pid)).then_some(()));
    let second = place.client();
    assert!(second.claim().unwrap().1.is_empty());
    die(second);
    place.end();
}
