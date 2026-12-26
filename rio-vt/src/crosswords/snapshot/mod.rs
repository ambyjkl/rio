//! A terminal's state as bytes, and the journal that brings a snapshot up
//! to date.
//!
//! A snapshot is what [`Crosswords::snapshot`] writes: a JSON header with
//! the modes, cursors, styles and the like, followed by the cells of both
//! screens as they are packed in memory. The journal is everything that
//! changed the terminal since: the output it parsed, its resizes and the
//! user's clears, in order. Parsing the journal on top of the snapshot
//! gives the terminal back exactly, so a frontend that keeps both outside
//! its own process can die at any moment and lose nothing.

mod grid;
pub mod record;
#[cfg(test)]
mod tests;

use super::*;
use crate::config::colors::term::COUNT;
use crate::performer::handler::Processor;
use grid::{write_rows, GridHeader, Input, CHARSETS};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Changes with the layout of the header or of `Square`: a snapshot
/// written by another layout is refused, never misread.
const MAGIC: &[u8; 8] = b"RIOSNAP1";

/// Where a terminal records what changes it, for a later [`restore`].
/// Called under the terminal lock, so records keep the order of the
/// changes.
pub trait Journal: Send {
    /// Append one record; see [`record`].
    fn append(&mut self, kind: u8, payload: &[u8]);

    /// Whether the journal has grown enough to be replaced by a snapshot.
    /// `lossy` when a snapshot would lose something the journal has: the
    /// images and registered glyphs.
    fn wants_snapshot(&self, lossy: bool) -> bool;

    /// Start the journal over on top of `snapshot`.
    fn replace(&mut self, snapshot: Vec<u8>);
}

/// The slot a terminal keeps its journal in.
#[derive(Default)]
pub(super) struct JournalSlot(Option<Box<dyn Journal>>);

impl std::fmt::Debug for JournalSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JournalSlot({})", self.0.is_some())
    }
}

#[derive(Debug)]
pub struct SnapshotError(String);

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SnapshotError {}

#[derive(Serialize, Deserialize)]
struct Header {
    columns: usize,
    lines: usize,
    cell_width: f32,
    cell_height: f32,
    mode: u32,
    keyboard: [u8; KEYBOARD_MODE_STACK_MAX_DEPTH],
    keyboard_idx: usize,
    inactive_keyboard: [u8; KEYBOARD_MODE_STACK_MAX_DEPTH],
    inactive_keyboard_idx: usize,
    modify_other_keys: u8,
    active_charset: u8,
    scroll_region: (i32, i32),
    tabs: Vec<bool>,
    colors: Vec<(usize, [f32; 4])>,
    title: String,
    title_stack: Vec<String>,
    current_directory: Option<std::path::PathBuf>,
    /// The shape and blink a program chose; `None` follows the
    /// configuration.
    cursor: Option<(CursorShape, bool)>,
    command_running_ms: Option<u64>,
    grid: GridHeader,
    inactive_grid: GridHeader,
}

impl<U: EventListener> Crosswords<U> {
    /// Record every change from here on in `journal`; see [`Journal`].
    pub fn set_journal(&mut self, journal: Option<Box<dyn Journal>>) {
        self.journal = JournalSlot(journal);
    }

    #[inline]
    pub fn record(&mut self, kind: u8, payload: &[u8]) {
        if let Some(journal) = &mut self.journal.0 {
            journal.append(kind, payload);
        }
    }

    /// Record the terminal's size, as a journal without a snapshot has to
    /// begin with.
    pub fn record_resize(&mut self, size: &impl Dimensions) {
        let mut payload = [0; 16];
        payload[..4].copy_from_slice(&(size.columns() as u32).to_le_bytes());
        payload[4..8].copy_from_slice(&(size.screen_lines() as u32).to_le_bytes());
        payload[8..12].copy_from_slice(&size.square_width().to_le_bytes());
        payload[12..].copy_from_slice(&size.square_height().to_le_bytes());
        self.record(record::RESIZE, &payload);
    }

    /// Replace a journal that grew large with a snapshot. To call between
    /// sequences only: the snapshot doesn't have the parser's state.
    pub fn compact_journal(&mut self) {
        let Some(mut journal) = self.journal.0.take() else {
            return;
        };
        if self.sync_update_started.is_none()
            && !self.graphics.kitty_chunking_state.is_transferring()
            && journal.wants_snapshot(self.has_unsaved_images())
        {
            journal.replace(self.snapshot());
        }
        self.journal.0 = Some(journal);
    }

    /// Images and registered glyphs, which snapshots don't have.
    fn has_unsaved_images(&self) -> bool {
        #[cfg(feature = "graphics")]
        if self.glyph_registry.is_some() {
            return true;
        }
        let inactive = &self.graphics.kitty_inactive_screen;
        !self.graphics.kitty_images.is_empty()
            || !self.graphics.atlas_placements.is_empty()
            || !inactive.kitty_images.is_empty()
            || !inactive.atlas_placements.is_empty()
    }

    /// The terminal as bytes, for [`Self::restore_snapshot`]. Everything
    /// but the images and registered glyphs, and what belongs to the
    /// viewer: the selection, vi mode and the scroll position.
    pub fn snapshot(&self) -> Vec<u8> {
        let running = self.command_started_at.map(|started| started.elapsed());
        let header = Header {
            columns: self.grid.columns(),
            lines: self.grid.screen_lines(),
            cell_width: self.graphics.cell_width,
            cell_height: self.graphics.cell_height,
            mode: (self.mode - Mode::VI).bits(),
            keyboard: self.keyboard_mode_stack,
            keyboard_idx: self.keyboard_mode_idx,
            inactive_keyboard: self.inactive_keyboard_mode_stack,
            inactive_keyboard_idx: self.inactive_keyboard_mode_idx,
            modify_other_keys: self.modify_other_keys,
            active_charset: self.active_charset as u8,
            scroll_region: (self.scroll_region.start.0, self.scroll_region.end.0),
            tabs: self.tabs.tabs.clone(),
            colors: (0..COUNT)
                .filter_map(|i| self.colors[i].map(|color| (i, color)))
                .collect(),
            title: self.title.clone(),
            title_stack: self.title_stack.clone(),
            current_directory: self.current_directory.clone(),
            cursor: (!self.cursor_is_default)
                .then_some((self.cursor_shape, self.blinking_cursor)),
            command_running_ms: running.map(|running| running.as_millis() as u64),
            grid: GridHeader::new(&self.grid),
            inactive_grid: GridHeader::new(&self.inactive_grid),
        };
        let header = serde_json::to_vec(&header).unwrap_or_default();
        let mut out = Vec::with_capacity(header.len() + 256 * 1024);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        write_rows(&self.grid, &mut out);
        write_rows(&self.inactive_grid, &mut out);
        out
    }

    /// Become the terminal `snapshot` was taken of, its size included.
    /// Left as it was on an error.
    pub fn restore_snapshot(&mut self, snapshot: &[u8]) -> Result<(), SnapshotError> {
        let mut input = Input(snapshot);
        if input.take(MAGIC.len())? != MAGIC {
            return Err(SnapshotError("it is of another version".into()));
        }
        let len = input.u32()?;
        let header: Header = serde_json::from_slice(input.take(len)?)
            .map_err(|err| SnapshotError(err.to_string()))?;
        let (lines, columns) = (header.lines, header.columns);
        if lines < MIN_LINES || columns < MIN_COLUMNS || header.tabs.len() != columns {
            return Err(SnapshotError("its size is invalid".into()));
        }

        let mode = Mode::from_bits_truncate(header.mode);
        // Only the primary screen scrolls into history.
        let history = self.grid.max_scroll_limit();
        let history = history.max(self.inactive_grid.max_scroll_limit());
        let (active, inactive) = if mode.contains(Mode::ALT_SCREEN) {
            (0, history)
        } else {
            (history, 0)
        };
        let grid = header.grid.read(&mut input, lines, columns, active)?;
        let inactive_grid = header
            .inactive_grid
            .read(&mut input, lines, columns, inactive)?;

        self.grid = grid;
        self.inactive_grid = inactive_grid;
        self.mode = mode;
        self.keyboard_mode_stack = header.keyboard;
        self.keyboard_mode_idx = header.keyboard_idx % KEYBOARD_MODE_STACK_MAX_DEPTH;
        self.inactive_keyboard_mode_stack = header.inactive_keyboard;
        self.inactive_keyboard_mode_idx =
            header.inactive_keyboard_idx % KEYBOARD_MODE_STACK_MAX_DEPTH;
        self.modify_other_keys = header.modify_other_keys;
        self.active_charset = CHARSETS[header.active_charset as usize % 4];
        let bottom = lines as i32;
        let (top, end) = header.scroll_region;
        self.scroll_region = if 0 <= top && top < end && end <= bottom {
            Line(top)..Line(end)
        } else {
            Line(0)..Line(bottom)
        };
        self.tabs = TabStops { tabs: header.tabs };
        self.colors = TermColors::default();
        for (index, color) in header.colors {
            if index < COUNT {
                self.colors[index] = Some(color);
            }
        }
        self.title = header.title;
        self.title_stack = header.title_stack;
        self.current_directory = header.current_directory;
        self.cursor_is_default = header.cursor.is_none();
        (self.cursor_shape, self.blinking_cursor) = match header.cursor {
            Some(style) => style,
            None => (self.default_cursor_shape, self.default_blinking_cursor),
        };
        self.command_started_at = header.command_running_ms.and_then(|ms| {
            crate::time::Instant::now().checked_sub(std::time::Duration::from_millis(ms))
        });
        self.selection = None;
        self.sync_update_started = None;
        self.vi_mode_cursor = ViModeCursor::new(self.grid.cursor.pos);
        self.damage = TermDamageState::new(lines);
        self.graphics.resize(&Size {
            columns,
            lines,
            cell_width: header.cell_width,
            cell_height: header.cell_height,
        });
        self.mark_fully_damaged();
        Ok(())
    }
}

/// The size a snapshot or a resize record carries.
struct Size {
    columns: usize,
    lines: usize,
    cell_width: f32,
    cell_height: f32,
}

impl Size {
    fn from_record(payload: &[u8]) -> Option<Self> {
        let field = |i: usize| payload.get(i * 4..i * 4 + 4)?.try_into().ok();
        let size = Self {
            columns: u32::from_le_bytes(field(0)?) as usize,
            lines: u32::from_le_bytes(field(1)?) as usize,
            cell_width: f32::from_le_bytes(field(2)?),
            cell_height: f32::from_le_bytes(field(3)?),
        };
        (size.columns >= MIN_COLUMNS && size.lines >= MIN_LINES).then_some(size)
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.columns
    }
    fn square_width(&self) -> f32 {
        self.cell_width
    }
    fn square_height(&self) -> f32 {
        self.cell_height
    }
}

/// Collects the events of a terminal being restored: only what the
/// frontend has to have again while it goes through what was parsed
/// before, everything once it reaches output nobody has seen yet.
#[derive(Clone, Default)]
pub struct RestoreListener(Arc<Mutex<Collected>>);

#[derive(Default)]
struct Collected {
    live: bool,
    events: Vec<RioEvent>,
}

impl EventListener for RestoreListener {
    fn send_event(&self, event: RioEvent, _: WindowId) {
        let mut collected = self.0.lock();
        let needed = match &event {
            RioEvent::UpdateGraphics { .. } => true,
            #[cfg(feature = "graphics")]
            RioEvent::GlyphProtocolInstalled { .. } => true,
            // A restored terminal is drawn in full anyway.
            RioEvent::TerminalDamaged(_) => false,
            _ => collected.live,
        };
        if needed {
            collected.events.push(event);
        }
    }
}

/// A terminal brought back by [`restore`].
pub struct Restored<U: EventListener> {
    pub terminal: Crosswords<U>,
    /// The parser, possibly in the middle of a sequence.
    pub parser: Processor,
    /// To send once the terminal can be found by its route.
    pub events: Vec<RioEvent>,
}

/// Bring `terminal`, a new one set up from the configuration, to the
/// state in `snapshot` and `journal`, reporting to `listener` from then on.
pub fn restore<U: EventListener>(
    mut terminal: Crosswords<RestoreListener>,
    snapshot: Option<&[u8]>,
    journal: &[u8],
    listener: U,
) -> Restored<U> {
    if let Some(Err(err)) = snapshot.map(|bytes| terminal.restore_snapshot(bytes)) {
        warn!("could not restore a terminal's snapshot: {err}");
    }
    let collected = terminal.event_proxy.0.clone();
    let mut parser = Processor::default();
    // Queries in output parsed before were answered then; answering them
    // again would type the answers into whatever runs now.
    let attached = record::iter(journal)
        .enumerate()
        .filter(|(_, (kind, _))| *kind == record::ATTACHED)
        .last()
        .map(|(i, _)| i);
    for (i, (kind, payload)) in record::iter(journal).enumerate() {
        match kind {
            record::OUTPUT | record::DETACHED => {
                let live = kind == record::DETACHED && attached.is_none_or(|at| i > at);
                collected.lock().live = live;
                parser.advance(&mut terminal, payload);
                if !live {
                    // Their answers came, or never will.
                    terminal.ui_queries_pending = 0;
                }
            }
            record::RESIZE => {
                if let Some(size) = Size::from_record(payload) {
                    terminal.resize(size);
                }
            }
            record::CLEAR_AND_RESET => terminal.clear_history_and_reset(),
            record::CLEAR_HISTORY => terminal.clear_saved_history(),
            _ => {}
        }
        collected.lock().live = false;
    }
    terminal.damage_event_in_flight = false;
    terminal.mark_fully_damaged();
    let events = mem::take(&mut collected.lock().events);
    Restored {
        terminal: terminal.with_listener(listener),
        parser,
        events,
    }
}
