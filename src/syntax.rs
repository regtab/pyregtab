//! Port of `ru.icc.regtab.itm.syntax`: the syntactic layer of an ITM instance.
//!
//! The Java object graph (Cell -> Row/Subrow/Subtable back-references) is
//! replaced by an arena: `SyntaxCore` owns flat vectors, links are indices.
//! Identity comparisons (`c.subrow() == a.subrow()`) become index equality.

use crate::util::{java_is_blank, CoreResult, Text};

#[cfg_attr(feature = "python", pyo3::pyclass(eq, eq_int, rename_all = "SCREAMING_SNAKE_CASE"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FontFamily {
    Serif,
    SansSerif,
    Monospaced,
}

#[cfg_attr(feature = "python", pyo3::pyclass(eq, eq_int, rename_all = "SCREAMING_SNAKE_CASE"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HorizontalAlignment {
    Left,
    Center,
    Right,
    Justify,
}

#[cfg_attr(feature = "python", pyo3::pyclass(eq, eq_int, rename_all = "SCREAMING_SNAKE_CASE"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerticalAlignment {
    Top,
    Center,
    Bottom,
    Justify,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CellColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl CellColor {
    pub const BLACK: CellColor = CellColor { r: 0, g: 0, b: 0 };
    pub const WHITE: CellColor = CellColor { r: 255, g: 255, b: 255 };
}

/// Merged-cell bounding box: (top_row, left_col, bottom_row, right_col).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BoundingBox {
    pub top_row: usize,
    pub left_col: usize,
    pub bottom_row: usize,
    pub right_col: usize,
}

/// Merged-cell geometry and formatting of a cell. Every field has a default
/// (the cell's own position, no borders, serif, white on black…); a cell
/// carries a `CellFormat` only once something was set (`CellData::format_mut`),
/// so a CSV-loaded million-cell grid does not pay ~60 bytes per cell for
/// values nobody set.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct CellFormat {
    pub bbox: BoundingBox,
    pub merged: bool,
    pub font_family: FontFamily,
    pub font_bold: bool,
    pub font_italic: bool,
    pub font_strikeout: bool,
    pub font_underline: bool,
    pub horz_align: HorizontalAlignment,
    pub vert_align: VerticalAlignment,
    pub left_border: bool,
    pub top_border: bool,
    pub right_border: bool,
    pub bottom_border: bool,
    pub bg_color: CellColor,
    pub fg_color: CellColor,
    pub rotation: f64,
}

impl CellFormat {
    pub fn default_for(row: usize, col: usize) -> Self {
        CellFormat {
            bbox: BoundingBox {
                top_row: row,
                left_col: col,
                bottom_row: row,
                right_col: col,
            },
            merged: false,
            font_family: FontFamily::Serif,
            font_bold: false,
            font_italic: false,
            font_strikeout: false,
            font_underline: false,
            horz_align: HorizontalAlignment::Left,
            vert_align: VerticalAlignment::Top,
            left_border: false,
            top_border: false,
            right_border: false,
            bottom_border: false,
            bg_color: CellColor::WHITE,
            fg_color: CellColor::BLACK,
            rotation: 0.0,
        }
    }
}

/// One cell: 32 bytes — the text (shared with the item derived from it),
/// the text flags and an optional box of geometry/formatting. The position
/// is not stored: a cell is always reached by `(row, col)` through
/// [`SyntaxCore::cell`].
#[derive(Clone, Debug)]
pub struct CellData {
    // content
    pub text: Text,
    pub text_blank: bool,
    pub text_multiline: bool,
    pub text_indent: u32,
    /// Geometry and formatting; `None` means all defaults.
    format: Option<Box<CellFormat>>,
}

impl CellData {
    fn new() -> Self {
        CellData {
            text: Text::from(""),
            text_blank: true,
            text_multiline: false,
            text_indent: 0,
            format: None,
        }
    }

    pub fn set_text(&mut self, text: impl Into<Text>) {
        let text: Text = text.into();
        self.text_blank = java_is_blank(&text);
        self.text_multiline = text.contains('\n');
        self.text_indent = text.chars().take_while(|&c| c == ' ').count() as u32;
        self.text = text;
    }

    /// The cell's geometry and formatting (defaults for its position when
    /// nothing was set).
    pub fn format(&self, row: usize, col: usize) -> CellFormat {
        match &self.format {
            Some(f) => **f,
            None => CellFormat::default_for(row, col),
        }
    }

    /// Mutable geometry and formatting, materialized on first use.
    pub fn format_mut(&mut self, row: usize, col: usize) -> &mut CellFormat {
        self.format
            .get_or_insert_with(|| Box::new(CellFormat::default_for(row, col)))
    }
}

#[derive(Clone, Debug)]
pub struct SubrowData {
    pub col_start: usize,
    pub col_end: usize,
}

#[derive(Clone, Debug)]
pub struct RowData {
    pub subrows: Vec<SubrowData>,
}

#[derive(Clone, Debug)]
pub struct SubtableData {
    pub row_start: usize,
    pub row_end: usize,
}

#[derive(Clone, Debug)]
pub struct SyntaxCore {
    pub num_rows: usize,
    pub num_cols: usize,
    cells: Vec<CellData>, // row-major
    pub rows: Vec<RowData>,
    pub subtables: Vec<SubtableData>,
}

impl SyntaxCore {
    /// Default structure: 1 subtable, N rows, 1 full-width subrow per row.
    pub fn new(num_rows: usize, num_cols: usize) -> CoreResult<Self> {
        if num_rows == 0 {
            return Err(format!("numRows must be positive: {num_rows}").into());
        }
        if num_cols == 0 {
            return Err(format!("numCols must be positive: {num_cols}").into());
        }
        let mut cells = Vec::with_capacity(num_rows * num_cols);
        let mut rows = Vec::with_capacity(num_rows);
        for _ in 0..num_rows {
            for _ in 0..num_cols {
                cells.push(CellData::new());
            }
            rows.push(RowData {
                subrows: vec![SubrowData {
                    col_start: 0,
                    col_end: num_cols - 1,
                }],
            });
        }
        Ok(SyntaxCore {
            num_rows,
            num_cols,
            cells,
            rows,
            subtables: vec![SubtableData {
                row_start: 0,
                row_end: num_rows - 1,
            }],
        })
    }

    /// Builds a table from ready rows of cell texts in one pass: `num_rows`
    /// is the number of rows, `num_cols` the given width or the widest row;
    /// shorter rows are padded with empty cells (the CLI runner contract).
    pub fn from_rows<S: Into<Text>>(rows: Vec<Vec<S>>, num_cols: Option<usize>) -> CoreResult<Self> {
        let num_rows = rows.len();
        let widest = rows.iter().map(Vec::len).max().unwrap_or(0);
        let num_cols = match num_cols {
            Some(n) => {
                if widest > n {
                    return Err(format!("a row has {widest} fields, numCols is {n}").into());
                }
                n
            }
            None => widest,
        };
        if num_rows == 0 {
            return Err(format!("numRows must be positive: {num_rows}").into());
        }
        if num_cols == 0 {
            return Err(format!("numCols must be positive: {num_cols}").into());
        }
        let mut cells = Vec::with_capacity(num_rows * num_cols);
        let mut table_rows = Vec::with_capacity(num_rows);
        for row in rows {
            let mut c = 0;
            for text in row {
                let mut cell = CellData::new();
                cell.set_text(text);
                cells.push(cell);
                c += 1;
            }
            while c < num_cols {
                cells.push(CellData::new());
                c += 1;
            }
            table_rows.push(RowData {
                subrows: vec![SubrowData {
                    col_start: 0,
                    col_end: num_cols - 1,
                }],
            });
        }
        Ok(SyntaxCore {
            num_rows,
            num_cols,
            cells,
            rows: table_rows,
            subtables: vec![SubtableData {
                row_start: 0,
                row_end: num_rows - 1,
            }],
        })
    }

    #[inline]
    pub fn cell(&self, row: usize, col: usize) -> &CellData {
        &self.cells[row * self.num_cols + col]
    }

    #[inline]
    pub fn cell_mut(&mut self, row: usize, col: usize) -> &mut CellData {
        &mut self.cells[row * self.num_cols + col]
    }

    pub fn check_bounds(&self, row: usize, col: usize) -> CoreResult<()> {
        if row >= self.num_rows {
            return Err(format!("row: {row}").into());
        }
        if col >= self.num_cols {
            return Err(format!("col: {col}").into());
        }
        Ok(())
    }

    /// Index of the subtable that contains the given row.
    pub fn subtable_of_row(&self, row: usize) -> Option<usize> {
        self.subtables
            .iter()
            .position(|st| st.row_start <= row && row <= st.row_end)
    }

    /// Index (within the row) of the subrow containing the given column.
    pub fn subrow_of(&self, row: usize, col: usize) -> Option<usize> {
        self.rows[row]
            .subrows
            .iter()
            .position(|sr| sr.col_start <= col && col <= sr.col_end)
    }

    pub(crate) fn cells_of_row_into(&self, row: usize, out: &mut Vec<(usize, usize)>) {
        out.clear();
        for sr in &self.rows[row].subrows {
            for c in sr.col_start..=sr.col_end {
                out.push((row, c));
            }
        }
    }

    /// Cells of a row in subrow order (matches Java `cellsOf(row)`).
    pub fn cells_of_row(&self, row: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        self.cells_of_row_into(row, &mut out);
        out
    }

    /// Redefines the subtable partitioning; replaces all subtables.
    pub fn define_subtables(&mut self, boundaries: &[usize]) -> CoreResult<()> {
        if boundaries.is_empty() {
            return Err("At least one boundary is required".into());
        }
        if boundaries[0] != 0 {
            return Err(format!("First boundary must be 0, got: {}", boundaries[0]).into());
        }
        for i in 1..boundaries.len() {
            if boundaries[i] <= boundaries[i - 1] {
                return Err(format!(
                    "Boundaries must be strictly ascending: {} >= {}",
                    boundaries[i - 1],
                    boundaries[i]
                )
                .into());
            }
            if boundaries[i] >= self.num_rows {
                return Err(format!("Boundary out of range: {}", boundaries[i]).into());
            }
        }
        self.subtables.clear();
        for i in 0..boundaries.len() {
            let row_start = boundaries[i];
            let row_end = if i + 1 < boundaries.len() {
                boundaries[i + 1] - 1
            } else {
                self.num_rows - 1
            };
            self.subtables.push(SubtableData { row_start, row_end });
        }
        Ok(())
    }

    /// Defines a subrow within a row. First call for a row replaces the
    /// default full-width subrow; subsequent calls append.
    pub fn define_subrow(&mut self, row: usize, col_start: usize, col_end: usize) -> CoreResult<()> {
        if row >= self.num_rows {
            return Err(format!("rowIndex: {row}").into());
        }
        if col_start >= self.num_cols {
            return Err(format!("colStart: {col_start}").into());
        }
        if col_end < col_start || col_end >= self.num_cols {
            return Err(format!("colEnd must be in [colStart, numCols-1]: {col_end}").into());
        }
        let row_data = &mut self.rows[row];
        let is_default = row_data.subrows.len() == 1
            && row_data.subrows[0].col_start == 0
            && row_data.subrows[0].col_end == self.num_cols - 1;
        if is_default {
            row_data.subrows.clear();
        }
        row_data.subrows.push(SubrowData { col_start, col_end });
        Ok(())
    }
}
