use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RowFrame {
    #[serde(rename = "b")]
    pub(crate) buffer: u64,
    #[serde(rename = "e")]
    pub(crate) epoch: u64,
    /// Logical identity of the first visible row within this epoch.
    #[serde(rename = "o")]
    pub(crate) origin: u64,
    #[serde(rename = "r")]
    pub(crate) rows: u16,
    #[serde(rename = "c")]
    pub(crate) cols: u16,
    #[serde(rename = "a")]
    pub(crate) alternate: bool,
    #[serde(rename = "y")]
    pub(crate) cursor_row: u16,
    #[serde(rename = "x")]
    pub(crate) cursor_col: u16,
    #[serde(rename = "v")]
    pub(crate) cursor_visible: bool,
    #[serde(rename = "p")]
    pub(crate) bracketed_paste: bool,
    #[serde(rename = "k")]
    pub(crate) checkpoint: bool,
    #[serde(rename = "s")]
    pub(crate) cells: Vec<RowRecord>,
}

#[derive(Clone, Debug)]
pub(crate) struct RowFramePart {
    pub(crate) buffer: u64,
    pub(crate) epoch: u64,
    pub(crate) part: u32,
    pub(crate) parts: u32,
    pub(crate) data: Vec<u8>,
}

pub(crate) const ROW_FRAME_PART_BYTES: usize = 128 * 1024;
pub(crate) const MAX_ROW_FRAME_BYTES: usize = 24 * 1024 * 1024;
pub(crate) const MAX_ROW_CELLS: usize = 1_048_576;
pub(crate) const MAX_CELL_CONTENT_BYTES: usize = 1024 * 1024;

impl RowFramePart {
    pub(crate) const HEADER_BYTES: usize = 24;

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::HEADER_BYTES + self.data.len());
        bytes.extend_from_slice(&self.buffer.to_be_bytes());
        bytes.extend_from_slice(&self.epoch.to_be_bytes());
        bytes.extend_from_slice(&self.part.to_be_bytes());
        bytes.extend_from_slice(&self.parts.to_be_bytes());
        bytes.extend_from_slice(&self.data);
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() <= Self::HEADER_BYTES {
            return None;
        }
        Some(Self {
            buffer: u64::from_be_bytes(bytes[0..8].try_into().ok()?),
            epoch: u64::from_be_bytes(bytes[8..16].try_into().ok()?),
            part: u32::from_be_bytes(bytes[16..20].try_into().ok()?),
            parts: u32::from_be_bytes(bytes[20..24].try_into().ok()?),
            data: bytes[Self::HEADER_BYTES..].to_vec(),
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RowRecord {
    #[serde(rename = "i")]
    pub(crate) id: u64,
    #[serde(rename = "n")]
    pub(crate) index: u16,
    #[serde(rename = "w")]
    pub(crate) wrapped: bool,
    #[serde(rename = "s")]
    pub(crate) start_col: u16,
    #[serde(rename = "c")]
    pub(crate) cells: Vec<CellRecord>,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct HistoryRows {
    pub(crate) buffer: u64,
    pub(crate) epoch: u64,
    pub(crate) start: u64,
    pub(crate) request_id: u64,
    pub(crate) available_start: u64,
    pub(crate) cols: u16,
    pub(crate) rows: Vec<RowRecord>,
}

pub(crate) const MAX_HISTORY_RANGE_ROWS: usize = 256;
pub(crate) const MAX_HISTORY_RANGE_BYTES: usize = 1024 * 1024;

pub(crate) fn encode_history_rows(rows: &HistoryRows) -> Option<Vec<u8>> {
    if rows.cols == 0
        || rows.rows.len() > MAX_HISTORY_RANGE_ROWS
        || rows.rows.iter().enumerate().any(|(index, row)| {
            row.id != rows.start.checked_add(index as u64).unwrap_or(u64::MAX)
                || row.start_col != 0
                || row.cells.len() != usize::from(rows.cols)
        })
    {
        return None;
    }
    let bytes = serde_json::to_vec(rows).ok()?;
    (bytes.len() <= MAX_HISTORY_RANGE_BYTES).then_some(bytes)
}

pub(crate) fn decode_history_rows(bytes: &[u8]) -> Option<HistoryRows> {
    if bytes.len() > MAX_HISTORY_RANGE_BYTES {
        return None;
    }
    let rows: HistoryRows = serde_json::from_slice(bytes).ok()?;
    if rows.cols == 0
        || rows.rows.len() > MAX_HISTORY_RANGE_ROWS
        || rows
            .rows
            .iter()
            .any(|row| row.start_col != 0 || row.cells.len() != usize::from(rows.cols))
    {
        return None;
    }
    Some(rows)
}
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct ObservedHistoryRows {
    pub(crate) buffer: u64,
    pub(crate) epoch: u64,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) cols: u16,
    pub(crate) rows: Vec<RowRecord>,
}

pub(crate) fn encode_observed_history(rows: &ObservedHistoryRows) -> Option<Vec<u8>> {
    if rows.cols == 0
        || rows.start > rows.end
        || rows.rows.len() > MAX_HISTORY_RANGE_ROWS
        || rows.rows.windows(2).any(|pair| pair[0].id >= pair[1].id)
        || rows.rows.iter().any(|row| {
            row.id < rows.start
                || row.id >= rows.end
                || row.start_col != 0
                || row.cells.len() != usize::from(rows.cols)
        })
    {
        return None;
    }
    let bytes = serde_json::to_vec(rows).ok()?;
    (bytes.len() <= MAX_HISTORY_RANGE_BYTES).then_some(bytes)
}

pub(crate) fn decode_observed_history(bytes: &[u8]) -> Option<ObservedHistoryRows> {
    if bytes.len() > MAX_HISTORY_RANGE_BYTES {
        return None;
    }
    let rows: ObservedHistoryRows = serde_json::from_slice(bytes).ok()?;
    if rows.cols == 0
        || rows.start > rows.end
        || rows.rows.len() > MAX_HISTORY_RANGE_ROWS
        || rows.rows.windows(2).any(|pair| pair[0].id >= pair[1].id)
        || rows.rows.iter().any(|row| {
            row.id < rows.start
                || row.id >= rows.end
                || row.start_col != 0
                || row.cells.len() != usize::from(rows.cols)
        })
    {
        return None;
    }
    Some(rows)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct CellRecord {
    #[serde(rename = "t")]
    pub(crate) contents: String,
    #[serde(rename = "w")]
    pub(crate) wide: bool,
    #[serde(rename = "c")]
    pub(crate) continuation: bool,
    #[serde(rename = "f")]
    pub(crate) foreground: ColorRecord,
    #[serde(rename = "g")]
    pub(crate) background: ColorRecord,
    #[serde(rename = "b")]
    pub(crate) bold: bool,
    #[serde(rename = "d")]
    pub(crate) dim: bool,
    #[serde(rename = "i")]
    pub(crate) italic: bool,
    #[serde(rename = "u")]
    pub(crate) underline: bool,
    #[serde(rename = "v")]
    pub(crate) inverse: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) enum ColorRecord {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// Compact wire representation. Identical adjacent cells are run-length encoded;
/// this is especially effective for the default blank cells in a checkpoint.
pub(crate) fn encode_row_frame(frame: &RowFrame) -> Option<Vec<u8>> {
    if frame.rows == 0
        || frame.cols == 0
        || usize::from(frame.rows) * usize::from(frame.cols) > MAX_ROW_CELLS
        || frame.cells.len() > u32::MAX as usize
    {
        return None;
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RW");
    out.push(2);
    out.extend_from_slice(&frame.buffer.to_be_bytes());
    out.extend_from_slice(&frame.epoch.to_be_bytes());
    out.extend_from_slice(&frame.origin.to_be_bytes());
    out.extend_from_slice(&frame.rows.to_be_bytes());
    out.extend_from_slice(&frame.cols.to_be_bytes());
    out.extend_from_slice(&frame.cursor_row.to_be_bytes());
    out.extend_from_slice(&frame.cursor_col.to_be_bytes());
    let flags = u8::from(frame.alternate)
        | (u8::from(frame.cursor_visible) << 1)
        | (u8::from(frame.bracketed_paste) << 2)
        | (u8::from(frame.checkpoint) << 3);
    out.push(flags);
    out.extend_from_slice(&(frame.cells.len() as u32).to_be_bytes());
    let mut total_cells = 0usize;
    let mut expanded_content_bytes = 0usize;
    for row in &frame.cells {
        total_cells = total_cells.checked_add(row.cells.len())?;
        if total_cells > MAX_ROW_CELLS
            || row.index >= frame.rows
            || row.id != frame.origin.checked_add(u64::from(row.index))?
            || row.cells.len() > u16::MAX as usize
            || usize::from(row.start_col) + row.cells.len() > usize::from(frame.cols)
        {
            return None;
        }
        out.extend_from_slice(&row.id.to_be_bytes());
        out.extend_from_slice(&row.index.to_be_bytes());
        out.extend_from_slice(&row.start_col.to_be_bytes());
        out.push(u8::from(row.wrapped));
        out.extend_from_slice(&(row.cells.len() as u16).to_be_bytes());
        let run_count = count_cell_runs(&row.cells);
        if run_count > u16::MAX as usize {
            return None;
        }
        out.extend_from_slice(&(run_count as u16).to_be_bytes());
        let mut start = 0;
        while start < row.cells.len() {
            let mut end = start + 1;
            while end < row.cells.len()
                && row.cells[end] == row.cells[start]
                && end - start < u16::MAX as usize
            {
                end += 1;
            }
            expanded_content_bytes = expanded_content_bytes.checked_add(
                row.cells[start]
                    .contents
                    .len()
                    .checked_mul(end - start)?,
            )?;
            if expanded_content_bytes > MAX_ROW_FRAME_BYTES {
                return None;
            }
            let cell_bytes = 15usize.checked_add(row.cells[start].contents.len())?;
            if out.len().checked_add(cell_bytes)? > MAX_ROW_FRAME_BYTES {
                return None;
            }
            out.extend_from_slice(&((end - start) as u16).to_be_bytes());
            encode_cell(&mut out, &row.cells[start])?;
            start = end;
        }
    }
    (out.len() <= MAX_ROW_FRAME_BYTES).then_some(out)
}

pub(crate) fn decode_row_frame(bytes: &[u8]) -> Option<RowFrame> {
    if bytes.len() > MAX_ROW_FRAME_BYTES || bytes.get(..3)? != b"RW\x02" {
        return None;
    }
    let mut pos = 3;
    let buffer = take_u64(bytes, &mut pos)?;
    let epoch = take_u64(bytes, &mut pos)?;
    let origin = take_u64(bytes, &mut pos)?;
    let rows = take_u16(bytes, &mut pos)?;
    let cols = take_u16(bytes, &mut pos)?;
    let cursor_row = take_u16(bytes, &mut pos)?;
    let cursor_col = take_u16(bytes, &mut pos)?;
    let flags = take_u8(bytes, &mut pos)?;
    if flags & !0x0f != 0
        || rows == 0
        || cols == 0
        || usize::from(rows) * usize::from(cols) > MAX_ROW_CELLS
    {
        return None;
    }
    let count = take_u32(bytes, &mut pos)? as usize;
    if count > usize::from(rows) * usize::from(cols)
        || count > bytes.len().saturating_sub(pos) / 17
    {
        return None;
    }
    let mut total_cells = 0usize;
    let mut total_content_bytes = 0usize;
    let mut cells = Vec::with_capacity(count);
    for _ in 0..count {
        let id = take_u64(bytes, &mut pos)?;
        let index = take_u16(bytes, &mut pos)?;
        let start_col = take_u16(bytes, &mut pos)?;
        let wrapped = match take_u8(bytes, &mut pos)? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let cell_count = take_u16(bytes, &mut pos)? as usize;
        let run_count = take_u16(bytes, &mut pos)? as usize;
        total_cells = total_cells.checked_add(cell_count)?;
        if total_cells > MAX_ROW_CELLS {
            return None;
        }
        if index >= rows
            || id != origin.checked_add(u64::from(index))?
            || usize::from(start_col) + cell_count > usize::from(cols)
            || run_count > cell_count
        {
            return None;
        }
        let mut row_cells = Vec::with_capacity(cell_count);
        for _ in 0..run_count {
            let run_len = take_u16(bytes, &mut pos)? as usize;
            if run_len == 0 || row_cells.len() + run_len > cell_count {
                return None;
            }
            let cell = decode_cell(bytes, &mut pos, run_len, &mut total_content_bytes)?;
            row_cells.extend(std::iter::repeat(cell).take(run_len));
        }
        if row_cells.len() != cell_count {
            return None;
        }
        cells.push(RowRecord {
            id,
            index,
            wrapped,
            start_col,
            cells: row_cells,
        });
    }
    if pos != bytes.len() {
        return None;
    }
    Some(RowFrame {
        buffer,
        epoch,
        origin,
        rows,
        cols,
        alternate: flags & 1 != 0,
        cursor_row,
        cursor_col,
        cursor_visible: flags & 2 != 0,
        bracketed_paste: flags & 4 != 0,
        checkpoint: flags & 8 != 0,
        cells,
    })
}

fn count_cell_runs(cells: &[CellRecord]) -> usize {
    let mut count = 0;
    let mut start = 0;
    while start < cells.len() {
        count += 1;
        let mut end = start + 1;
        while end < cells.len() && cells[end] == cells[start] && end - start < u16::MAX as usize
        {
            end += 1;
        }
        start = end;
    }
    count
}

fn encode_cell(out: &mut Vec<u8>, cell: &CellRecord) -> Option<()> {
    let flags = u8::from(cell.wide)
        | (u8::from(cell.continuation) << 1)
        | (u8::from(cell.bold) << 2)
        | (u8::from(cell.dim) << 3)
        | (u8::from(cell.italic) << 4)
        | (u8::from(cell.underline) << 5)
        | (u8::from(cell.inverse) << 6);
    out.push(flags);
    encode_color(out, cell.foreground);
    encode_color(out, cell.background);
    let content = cell.contents.as_bytes();
    if content.len() > MAX_CELL_CONTENT_BYTES {
        return None;
    }
    out.extend_from_slice(&u32::try_from(content.len()).ok()?.to_be_bytes());
    out.extend_from_slice(content);
    Some(())
}

fn encode_color(out: &mut Vec<u8>, color: ColorRecord) {
    match color {
        ColorRecord::Default => out.push(0),
        ColorRecord::Indexed(index) => {
            out.push(1);
            out.push(index);
        }
        ColorRecord::Rgb(r, g, b) => {
            out.push(2);
            out.extend_from_slice(&[r, g, b]);
        }
    }
}

fn decode_cell(
    bytes: &[u8],
    pos: &mut usize,
    run_len: usize,
    total_content_bytes: &mut usize,
) -> Option<CellRecord> {
    let flags = take_u8(bytes, pos)?;
    if flags & 0x80 != 0 {
        return None;
    }
    let foreground = decode_color(bytes, pos)?;
    let background = decode_color(bytes, pos)?;
    let len = take_u32(bytes, pos)? as usize;
    if len > MAX_CELL_CONTENT_BYTES {
        return None;
    }
    let expanded_len = len.checked_mul(run_len)?;
    *total_content_bytes = total_content_bytes.checked_add(expanded_len)?;
    if *total_content_bytes > MAX_ROW_FRAME_BYTES {
        return None;
    }
    let end = pos.checked_add(len)?;
    let contents = std::str::from_utf8(bytes.get(*pos..end)?).ok()?.to_owned();
    *pos = end;
    Some(CellRecord {
        contents,
        wide: flags & 1 != 0,
        continuation: flags & 2 != 0,
        bold: flags & 4 != 0,
        dim: flags & 8 != 0,
        italic: flags & 16 != 0,
        underline: flags & 32 != 0,
        inverse: flags & 64 != 0,
        foreground,
        background,
    })
}

fn decode_color(bytes: &[u8], pos: &mut usize) -> Option<ColorRecord> {
    match take_u8(bytes, pos)? {
        0 => Some(ColorRecord::Default),
        1 => Some(ColorRecord::Indexed(take_u8(bytes, pos)?)),
        2 => Some(ColorRecord::Rgb(
            take_u8(bytes, pos)?,
            take_u8(bytes, pos)?,
            take_u8(bytes, pos)?,
        )),
        _ => None,
    }
}

fn take_u8(bytes: &[u8], pos: &mut usize) -> Option<u8> {
    let value = *bytes.get(*pos)?;
    *pos += 1;
    Some(value)
}

fn take_u16(bytes: &[u8], pos: &mut usize) -> Option<u16> {
    let end = pos.checked_add(2)?;
    let value = u16::from_be_bytes(bytes.get(*pos..end)?.try_into().ok()?);
    *pos = end;
    Some(value)
}

fn take_u32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let end = pos.checked_add(4)?;
    let value = u32::from_be_bytes(bytes.get(*pos..end)?.try_into().ok()?);
    *pos = end;
    Some(value)
}

fn take_u64(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let end = pos.checked_add(8)?;
    let value = u64::from_be_bytes(bytes.get(*pos..end)?.try_into().ok()?);
    *pos = end;
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repeated_cell_frame(cols: u16, run_len: u16, content_len: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RW\x02");
        bytes.extend_from_slice(&1_u64.to_be_bytes());
        bytes.extend_from_slice(&1_u64.to_be_bytes());
        bytes.extend_from_slice(&0_u64.to_be_bytes());
        bytes.extend_from_slice(&1_u16.to_be_bytes());
        bytes.extend_from_slice(&cols.to_be_bytes());
        bytes.extend_from_slice(&0_u16.to_be_bytes());
        bytes.extend_from_slice(&0_u16.to_be_bytes());
        bytes.push(8); // checkpoint
        bytes.extend_from_slice(&1_u32.to_be_bytes());
        bytes.extend_from_slice(&0_u64.to_be_bytes());
        bytes.extend_from_slice(&0_u16.to_be_bytes());
        bytes.extend_from_slice(&0_u16.to_be_bytes());
        bytes.push(0); // not wrapped
        bytes.extend_from_slice(&cols.to_be_bytes());
        bytes.extend_from_slice(&1_u16.to_be_bytes());
        bytes.extend_from_slice(&run_len.to_be_bytes());
        bytes.extend_from_slice(&[0, 0, 0]); // flags, default fg/bg
        bytes.extend_from_slice(&(content_len as u32).to_be_bytes());
        let new_len = bytes.len().checked_add(content_len).unwrap();
        bytes.resize(new_len, b'x');
        bytes
    }

    #[test]
    fn rejects_cell_content_expansion_before_allocating_repeated_strings() {
        let aggregate_overflow = repeated_cell_frame(600, 600, 64 * 1024);
        assert!(decode_row_frame(&aggregate_overflow).is_none());

        let oversized_cell =
            repeated_cell_frame(1, 1, MAX_CELL_CONTENT_BYTES + 1);
        assert!(decode_row_frame(&oversized_cell).is_none());
    }
}
