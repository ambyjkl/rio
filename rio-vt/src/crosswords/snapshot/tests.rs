use super::*;
use crate::crosswords::square::{ContentTag, Extras};
use crate::crosswords::style::Style;
use crate::event::VoidListener;

/// A journal the test can read, compacted once longer than its limit.
#[derive(Clone)]
struct Buffer {
    saved: Arc<Mutex<(Option<Vec<u8>>, Vec<u8>)>>,
    limit: usize,
}

impl Buffer {
    fn new(limit: usize) -> Self {
        let saved = Default::default();
        Self { saved, limit }
    }
}

fn push(journal: &mut Vec<u8>, kind: u8, payload: &[u8]) {
    journal.extend_from_slice(&record::header(kind, payload.len()));
    journal.extend_from_slice(payload);
}

impl Journal for Buffer {
    fn append(&mut self, kind: u8, payload: &[u8]) {
        push(&mut self.saved.lock().1, kind, payload);
    }
    fn wants_snapshot(&self, _: bool) -> bool {
        self.saved.lock().1.len() > self.limit
    }
    fn replace(&mut self, snapshot: Vec<u8>) {
        *self.saved.lock() = (Some(snapshot), Vec::new());
    }
}

fn size(columns: usize, lines: usize) -> Size {
    Size {
        columns,
        lines,
        cell_width: 10.,
        cell_height: 20.,
    }
}

fn new<U: EventListener>(listener: U, history: usize) -> Crosswords<U> {
    let window = WindowId::from(0);
    Crosswords::new(
        size(20, 5),
        CursorShape::Block,
        listener,
        window,
        0,
        history,
    )
}

fn restore_new(snapshot: Option<&[u8]>, journal: &[u8]) -> Restored<VoidListener> {
    let terminal = new(RestoreListener::default(), 100);
    restore(terminal, snapshot, journal, VoidListener)
}

fn feed(terminal: &mut Crosswords<VoidListener>, parser: &mut Processor, bytes: &[u8]) {
    terminal.record(record::OUTPUT, bytes);
    parser.advance(terminal, bytes);
    if parser.is_idle() {
        terminal.compact_journal();
    }
}

fn cell(grid: &Grid<Square>, line: i32, col: usize) -> (Square, Style, Option<Extras>) {
    let mut cell = grid[Line(line)][Column(col)];
    let style = grid.style_of(&cell);
    let extras = cell
        .extras_id_checked()
        .and_then(|id| grid.extras_table.get(id))
        .cloned();
    if cell.content_tag() == ContentTag::Codepoint {
        cell.set_style_id(0);
        cell.set_extras_id(None);
    }
    (cell, style, extras)
}

fn assert_same_grid(a: &Grid<Square>, b: &Grid<Square>) {
    assert_eq!(a.columns(), b.columns());
    assert_eq!(a.screen_lines(), b.screen_lines());
    assert_eq!(a.history_size(), b.history_size());
    assert_eq!(a.lines_evicted(), b.lines_evicted());
    for line in -(a.history_size() as i32)..a.screen_lines() as i32 {
        let (row, other) = (&a[Line(line)], &b[Line(line)]);
        assert_eq!(row.semantic_prompt, other.semantic_prompt);
        for col in 0..a.columns() {
            assert_eq!(cell(a, line, col), cell(b, line, col), "{line} {col}");
        }
    }
    for (a, b) in [(&a.cursor, &b.cursor), (&a.saved_cursor, &b.saved_cursor)] {
        assert_eq!(a.pos, b.pos);
        assert_eq!(a.pending_style, b.pending_style);
        for g in CHARSETS {
            assert_eq!(a.charsets[g], b.charsets[g]);
        }
        assert_eq!(a.should_wrap, b.should_wrap);
    }
}

fn assert_same(a: &Crosswords<VoidListener>, b: &Crosswords<VoidListener>) {
    assert_same_grid(&a.grid, &b.grid);
    assert_same_grid(&a.inactive_grid, &b.inactive_grid);
    assert_eq!(a.mode.bits(), b.mode.bits());
    assert_eq!(a.scroll_region, b.scroll_region);
    assert_eq!(a.tabs.tabs, b.tabs.tabs);
    for i in 0..COUNT {
        assert_eq!(a.colors[i], b.colors[i]);
    }
    assert_eq!(a.title, b.title);
    assert_eq!(a.title_stack, b.title_stack);
    assert_eq!(a.current_directory, b.current_directory);
    assert_eq!(a.keyboard_mode_stack, b.keyboard_mode_stack);
    assert_eq!(a.keyboard_mode_idx, b.keyboard_mode_idx);
    assert_eq!(a.modify_other_keys, b.modify_other_keys);
    assert_eq!(a.active_charset, b.active_charset);
    assert_eq!(a.cursor_shape, b.cursor_shape);
    assert_eq!(a.blinking_cursor, b.blinking_cursor);
    assert_eq!(
        a.command_started_at.is_some(),
        b.command_started_at.is_some()
    );
}

fn session() -> Vec<String> {
    let line = |i| {
        let color = i % 8;
        format!("\x1b[3{color}mline {i}\x1b[0m \x1b[48;2;1;2;{i}mrgb\x1b[0m past the edge\r\n")
    };
    let rest = [
        "\x1b]133;A\x07$ \x1b]133;C\x07",
        "\x1b]2;a title\x07\x1b[22;2t\x1b]2;another\x07",
        "\x1b]7;file:///tmp\x07",
        "\x1b]8;id=x;https://example.org\x07link\x1b]8;;\x07",
        "e\u{301}日本 👨\u{200d}👩\u{200d}👧",
        "\x1b]4;3;#102030\x07\x1b]11;#010203\x07",
        "\x1b[3g\x1b[5G\x1bH",
        "\x1b[4:3;58;2;9;8;7munder",
        "\x1b[5 q\x1b[>4;2m\x1b[>1u\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?1h",
        "\x1b(0qqq\x1b7",
        "\x1b[?1049h\x1b[2;4r\x1b[41m\x1b[2J\x1b[Hfull\x1b[3;3Hscreen\x1b[?25l",
        "\x1b[44m\x1b[K",
        "\x1b[?1049l\r\nback",
    ];
    let rest = rest.into_iter().map(String::from);
    (0..40).map(line).chain(rest).collect()
}

#[test]
fn snapshots_and_journals_restore_the_same_terminal() {
    // Compacted never, always and now and then.
    for limit in [usize::MAX, 0, 300] {
        let buffer = Buffer::new(limit);
        let mut terminal = new(VoidListener, 100);
        terminal.set_journal(Some(Box::new(buffer.clone())));
        let mut parser = Processor::default();
        for (i, chunk) in session().iter().enumerate() {
            feed(&mut terminal, &mut parser, chunk.as_bytes());
            if i == 20 {
                terminal.resize(size(17, 7));
            }
            let (snapshot, journal) = buffer.saved.lock().clone();
            assert!(limit != 0 || snapshot.is_some());
            let restored = restore_new(snapshot.as_deref(), &journal);
            assert_same(&terminal, &restored.terminal);
        }
    }
}

#[test]
fn a_cut_sequence_continues_after_the_restore() {
    let buffer = Buffer::new(0);
    let mut terminal = new(VoidListener, 100);
    terminal.set_journal(Some(Box::new(buffer.clone())));
    let mut parser = Processor::default();
    feed(&mut terminal, &mut parser, b"plain\x1b[3");
    let (snapshot, journal) = buffer.saved.lock().clone();
    assert!(snapshot.is_none(), "it would lose the half sequence");

    let mut restored = restore_new(None, &journal);
    restored.parser.advance(&mut restored.terminal, b"1mred");
    parser.advance(&mut terminal, b"1mred");
    assert_same(&terminal, &restored.terminal);
}

#[test]
fn a_smaller_history_keeps_the_newest_lines() {
    let mut terminal = new(VoidListener, 100);
    let mut parser = Processor::default();
    for i in 0..50 {
        parser.advance(&mut terminal, format!("{i}\r\n").as_bytes());
    }
    let mut small = new(VoidListener, 10);
    small.restore_snapshot(&terminal.snapshot()).unwrap();
    assert_eq!(small.grid.history_size(), 10);
    assert_eq!(small.grid[Line(3)][Column(1)].c(), '9');
    assert_eq!(small.grid[Line(-10)][Column(0)].c(), '3');
}

#[test]
fn only_unseen_queries_are_answered() {
    let mut journal = Vec::new();
    push(&mut journal, record::OUTPUT, b"\x1b[c\x07");
    push(&mut journal, record::DETACHED, b"\x1b[c");
    push(&mut journal, record::ATTACHED, b"");
    push(&mut journal, record::OUTPUT, b"\x1b[5n");
    push(&mut journal, record::DETACHED, b"new\x1b[6n");
    push(&mut journal, record::OUTPUT, b"cut short");
    journal.pop();

    let restored = restore_new(None, &journal);
    let replies: Vec<_> = restored
        .events
        .iter()
        .filter_map(|event| match event {
            RioEvent::PtyWrite(_, text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(replies, ["\x1b[1;4R"]);
}

#[test]
fn a_damaged_snapshot_is_refused() {
    let mut terminal = new(VoidListener, 100);
    let snapshot = terminal.snapshot();
    for len in 0..snapshot.len() {
        assert!(terminal.restore_snapshot(&snapshot[..len]).is_err());
    }
    assert!(terminal.restore_snapshot(b"RIOSNAP0rest").is_err());
}
