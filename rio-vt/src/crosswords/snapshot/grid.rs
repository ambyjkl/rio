//! One screen's part of a snapshot.

use super::SnapshotError;
use crate::config::colors::AnsiColor;
use crate::crosswords::grid::row::{Row, SemanticPrompt};
use crate::crosswords::grid::{Dimensions, Grid};
use crate::crosswords::pos::{
    CharsetIndex, Charsets, Column, Cursor, Line, Pos, StandardCharset,
};
use crate::crosswords::square::{ContentTag, Extras, Hyperlink, Square};
use crate::crosswords::style::{Style, StyleFlags};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) struct GridHeader {
    rows: usize,
    evicted: u64,
    cursor: CursorHeader,
    saved_cursor: CursorHeader,
    /// Indexed by the style ids in the cells.
    styles: Vec<StyleHeader>,
    /// By the extras ids in the cells.
    extras: Vec<(u16, ExtrasHeader)>,
}

#[derive(Serialize, Deserialize)]
struct CursorHeader {
    row: i32,
    col: usize,
    style: StyleHeader,
    hyperlink: Option<(String, String)>,
    /// Which of G0 to G3 draw lines.
    line_drawing: [bool; 4],
    should_wrap: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
struct StyleHeader {
    fg: AnsiColor,
    bg: AnsiColor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    underline: Option<AnsiColor>,
    #[serde(default)]
    flags: u16,
}

#[derive(Serialize, Deserialize)]
struct ExtrasHeader {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    zerowidth: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hyperlink: Option<(String, String)>,
}

impl From<Style> for StyleHeader {
    fn from(style: Style) -> Self {
        Self {
            fg: style.fg,
            bg: style.bg,
            underline: style.underline_color,
            flags: style.flags.bits(),
        }
    }
}

impl From<StyleHeader> for Style {
    fn from(style: StyleHeader) -> Self {
        Self {
            fg: style.fg,
            bg: style.bg,
            underline_color: style.underline,
            flags: StyleFlags::from_bits_truncate(style.flags),
        }
    }
}

fn link(hyperlink: &Hyperlink) -> (String, String) {
    (hyperlink.id().to_owned(), hyperlink.uri().to_owned())
}

pub(super) const CHARSETS: [CharsetIndex; 4] = [
    CharsetIndex::G0,
    CharsetIndex::G1,
    CharsetIndex::G2,
    CharsetIndex::G3,
];

impl CursorHeader {
    fn new(grid: &Grid<Square>, cursor: &Cursor<Square>) -> Self {
        Self {
            row: cursor.pos.row.0,
            col: cursor.pos.col.0,
            style: cursor.pending_style.into(),
            hyperlink: cursor
                .template
                .extras_id_checked()
                .and_then(|id| grid.extras_table.get(id))
                .and_then(|extras| extras.hyperlink.as_ref())
                .map(link),
            line_drawing: CHARSETS.map(|g| {
                cursor.charsets[g] == StandardCharset::SpecialCharacterAndLineDrawing
            }),
            should_wrap: cursor.should_wrap,
        }
    }

    fn restore(&self, grid: &mut Grid<Square>) -> Cursor<Square> {
        let mut charsets = Charsets::default();
        for (g, lines) in CHARSETS.into_iter().zip(self.line_drawing) {
            if lines {
                charsets[g] = StandardCharset::SpecialCharacterAndLineDrawing;
            }
        }
        let mut template = Square::default();
        if let Some((id, uri)) = &self.hyperlink {
            let id = grid.extras_table.alloc(Extras {
                hyperlink: Some(Hyperlink::new(Some(id), uri)),
                ..Default::default()
            });
            template.set_extras_id((id != 0).then_some(id));
        }
        Cursor {
            pos: Pos::new(
                Line(self.row.clamp(0, grid.screen_lines() as i32 - 1)),
                Column(self.col.min(grid.columns() - 1)),
            ),
            template,
            pending_style: self.style.into(),
            style_dirty: true,
            charsets,
            should_wrap: self.should_wrap,
        }
    }
}

impl GridHeader {
    pub(super) fn new(grid: &Grid<Square>) -> Self {
        Self {
            rows: grid.total_lines(),
            evicted: grid.lines_evicted(),
            cursor: CursorHeader::new(grid, &grid.cursor),
            saved_cursor: CursorHeader::new(grid, &grid.saved_cursor),
            styles: grid.styles().iter().map(|style| (*style).into()).collect(),
            extras: grid
                .extras_table
                .entries()
                .map(|(id, extras)| {
                    let extras = ExtrasHeader {
                        zerowidth: extras.zerowidth.iter().collect(),
                        hyperlink: extras.hyperlink.as_ref().map(link),
                    };
                    (id, extras)
                })
                .collect(),
        }
    }

    /// The grid this header and the rows in `input` describe, keeping up
    /// to `history` lines that scrolled off the screen.
    pub(super) fn read(
        &self,
        input: &mut Input,
        lines: usize,
        columns: usize,
        history: usize,
    ) -> Result<Grid<Square>, SnapshotError> {
        if self.rows < lines {
            return Err(SnapshotError("too few rows".into()));
        }
        let mut grid = Grid::new(lines, columns, history);

        // Ids are local to the table that made them: map them to this one's.
        let styles: Vec<_> = self
            .styles
            .iter()
            .map(|style| grid.intern_restored_style((*style).into()))
            .collect();
        let mut extras = vec![0u16; u16::MAX as usize + 1];
        for (id, header) in &self.extras {
            extras[*id as usize] = grid.extras_table.alloc(Extras {
                zerowidth: header.zerowidth.chars().collect(),
                hyperlink: header
                    .hyperlink
                    .as_ref()
                    .map(|(id, uri)| Hyperlink::new(Some(id), uri)),
                ..Default::default()
            });
        }

        let mut rows = Vec::new();
        for _ in 0..self.rows {
            let flags = input.take(1)?[0];
            let used = input.u32()?;
            if used > columns {
                return Err(SnapshotError("a row is too wide".into()));
            }
            let mut row: Row<Square> = Row::new(columns);
            let cells = input.take(used * 8)?.chunks_exact(8);
            for (cell, raw) in row.inner.iter_mut().zip(cells) {
                *cell = Square::from_raw(u64::from_le_bytes(raw.try_into().unwrap()));
                if cell.content_tag() != ContentTag::Codepoint {
                    continue;
                }
                let style = styles.get(cell.style_id() as usize).copied();
                cell.set_style_id(style.unwrap_or_default());
                let id = cell.extras_id().map_or(0, |id| extras[id as usize]);
                cell.set_extras_id((id != 0).then_some(id));
                row.has_styles |= cell.style_id() != 0;
                row.has_extras |= id != 0;
            }
            row.occ = used;
            row.kitty_virtual_placeholder = flags & 4 != 0;
            row.semantic_prompt = match flags & 3 {
                1 => SemanticPrompt::Prompt,
                2 => SemanticPrompt::PromptContinuation,
                _ => SemanticPrompt::None,
            };
            rows.push(row);
        }
        grid.restore_rows(rows, self.evicted);
        grid.cursor = self.cursor.restore(&mut grid);
        grid.saved_cursor = self.saved_cursor.restore(&mut grid);
        grid.sync_template_style();
        Ok(grid)
    }
}

/// Rows oldest first: the flags, the count of cells up to the last one
/// that isn't blank, those cells.
pub(super) fn write_rows(grid: &Grid<Square>, out: &mut Vec<u8>) {
    let history = grid.history_size() as i32;
    for line in -history..grid.screen_lines() as i32 {
        let row = &grid[Line(line)];
        let last = row.inner.iter().rposition(|cell| cell.raw() != 0);
        let used = last.map_or(0, |last| last + 1);
        let prompt = match row.semantic_prompt {
            SemanticPrompt::None => 0,
            SemanticPrompt::Prompt => 1,
            SemanticPrompt::PromptContinuation => 2,
        };
        out.push(prompt | ((row.kitty_virtual_placeholder as u8) << 2));
        out.extend_from_slice(&(used as u32).to_le_bytes());
        out.extend(row.inner[..used].iter().flat_map(|c| c.raw().to_le_bytes()));
    }
}

/// What is left to read of a snapshot.
pub(super) struct Input<'a>(pub(super) &'a [u8]);

impl<'a> Input<'a> {
    pub(super) fn take(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        if len > self.0.len() {
            return Err(SnapshotError("it is cut short".into()));
        }
        let (taken, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(taken)
    }

    pub(super) fn u32(&mut self) -> Result<usize, SnapshotError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()) as usize)
    }
}
