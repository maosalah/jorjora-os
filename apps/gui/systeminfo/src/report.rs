//! The content model of a System Information section (a list of blocks:
//! headings, key/value rows, status rows, meters, tables, notes) and its
//! plain-text rendering for "Copy" and "Save Report…".
//!
//! Pure (`alloc` only) so the host tests compile it verbatim. All strings
//! arrive already translated; the painter (`main.rs`) and the text
//! renderer here read the same blocks, so the report always matches what
//! is on screen.

use alloc::string::String;
use alloc::vec::Vec;

use crate::hwdb::natural_cmp;

/// How a status value is tinted on screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Good,
    Warn,
    Bad,
    Neutral,
}

/// A table column: title, relative width, trailing-aligned (numbers).
#[derive(Clone, Debug)]
pub struct Col {
    pub title: String,
    pub weight: u16,
    pub right: bool,
}

impl Col {
    pub fn new(title: &str, weight: u16, right: bool) -> Col {
        Col { title: String::from(title), weight, right }
    }
}

/// A sortable table. `id` keys its sort state in the app.
#[derive(Clone, Debug)]
pub struct Table {
    pub id: u8,
    pub cols: Vec<Col>,
    pub rows: Vec<Vec<String>>,
    /// Optional per-cell sort keys, same shape as `rows` (empty = sort by
    /// the displayed text). Numeric columns put zero-padded numbers here so
    /// "900 KB" sorts below "1.2 MB".
    pub keys: Vec<Vec<String>>,
    /// Shown instead of rows when there are none.
    pub empty: String,
}

impl Table {
    pub fn new(id: u8, cols: Vec<Col>, empty: &str) -> Table {
        Table { id, cols, rows: Vec::new(), keys: Vec::new(), empty: String::from(empty) }
    }
    /// Add a row whose cells sort by their text.
    pub fn row(&mut self, cells: Vec<String>) {
        self.keys.push(cells.clone());
        self.rows.push(cells);
    }
    /// Add a row with explicit sort keys (`None` = the cell text).
    pub fn row_keyed(&mut self, cells: Vec<String>, keys: Vec<Option<String>>) {
        let k = cells.iter().enumerate().map(|(i, c)| keys.get(i).cloned().flatten().unwrap_or_else(|| c.clone())).collect();
        self.keys.push(k);
        self.rows.push(cells);
    }
}

/// A zero-padded decimal sort key for `n`.
pub fn num_key(n: u64) -> String {
    alloc::format!("{:020}", n)
}

#[derive(Clone, Debug)]
pub enum Block {
    Heading(String),
    Kv(String, String),
    Status(String, String, Tone),
    /// Label, used, total, caption (e.g. "1.2 GB of 2 GB").
    Meter(String, u64, u64, String),
    Table(Table),
    Note(String),
}

/// Sort a table's rows by column `col` (natural order of its sort keys),
/// descending if `desc`. Ties keep their original order (stable sort).
pub fn sort_table(t: &mut Table, col: usize, desc: bool) {
    let keyed = t.keys.len() == t.rows.len();
    let mut idx: Vec<usize> = (0..t.rows.len()).collect();
    {
        let key = |i: usize| -> &str {
            let src = if keyed { &t.keys[i] } else { &t.rows[i] };
            src.get(col).map(|s| s.as_str()).unwrap_or("")
        };
        idx.sort_by(|&a, &b| {
            let o = natural_cmp(key(a), key(b));
            if desc { o.reverse() } else { o }
        });
    }
    let rows = core::mem::take(&mut t.rows);
    let mut rows: Vec<Option<Vec<String>>> = rows.into_iter().map(Some).collect();
    t.rows = idx.iter().map(|&i| rows[i].take().unwrap_or_default()).collect();
    if keyed {
        let mut keys: Vec<Option<Vec<String>>> = core::mem::take(&mut t.keys).into_iter().map(Some).collect();
        t.keys = idx.iter().map(|&i| keys[i].take().unwrap_or_default()).collect();
    }
}

fn width(s: &str) -> usize {
    s.chars().count()
}

fn pad_to(out: &mut String, s: &str, w: usize, right: bool) {
    let n = width(s);
    if right {
        out.extend(core::iter::repeat(' ').take(w.saturating_sub(n)));
        out.push_str(s);
    } else {
        out.push_str(s);
        out.extend(core::iter::repeat(' ').take(w.saturating_sub(n)));
    }
}

/// Plain-text rendering of one section: a title underlined with `=`, then
/// each block. Consecutive key/value rows share one aligned key column;
/// tables get space-padded columns and a dashed rule under the header.
pub fn section_text(title: &str, blocks: &[Block]) -> String {
    let mut out = String::new();
    out.push_str(title);
    out.push('\n');
    out.extend(core::iter::repeat('=').take(width(title).max(3)));
    out.push('\n');
    let mut i = 0;
    while i < blocks.len() {
        match &blocks[i] {
            Block::Heading(h) => {
                out.push('\n');
                out.push_str(h);
                out.push('\n');
                out.extend(core::iter::repeat('-').take(width(h).max(3)));
                out.push('\n');
                i += 1;
            }
            Block::Kv(..) | Block::Status(..) | Block::Meter(..) => {
                // A run of key/value-like rows: align the values.
                let start = i;
                while i < blocks.len() && matches!(blocks[i], Block::Kv(..) | Block::Status(..) | Block::Meter(..)) {
                    i += 1;
                }
                let key = |b: &Block| -> usize {
                    match b {
                        Block::Kv(k, _) | Block::Status(k, _, _) | Block::Meter(k, _, _, _) => width(k),
                        _ => 0,
                    }
                };
                let kw = blocks[start..i].iter().map(key).max().unwrap_or(0);
                for b in &blocks[start..i] {
                    let (k, v) = match b {
                        Block::Kv(k, v) | Block::Status(k, v, _) | Block::Meter(k, _, _, v) => (k, v),
                        _ => continue,
                    };
                    out.push_str("  ");
                    pad_to(&mut out, k, kw, false);
                    out.push_str("  ");
                    out.push_str(v);
                    out.push('\n');
                }
            }
            Block::Table(t) => {
                out.push('\n');
                if t.rows.is_empty() {
                    out.push_str("  ");
                    out.push_str(&t.empty);
                    out.push('\n');
                } else {
                    let mut ws: Vec<usize> = t.cols.iter().map(|c| width(&c.title)).collect();
                    for r in &t.rows {
                        for (k, cell) in r.iter().enumerate().take(ws.len()) {
                            ws[k] = ws[k].max(width(cell));
                        }
                    }
                    let line = |out: &mut String, cells: &mut dyn Iterator<Item = (usize, &str)>| {
                        out.push_str("  ");
                        let mut first = true;
                        for (k, cell) in cells {
                            if !first {
                                out.push_str("  ");
                            }
                            first = false;
                            pad_to(out, cell, ws[k], t.cols[k].right);
                        }
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        out.push('\n');
                    };
                    line(&mut out, &mut t.cols.iter().enumerate().map(|(k, c)| (k, c.title.as_str())));
                    out.push_str("  ");
                    let total: usize = ws.iter().sum::<usize>() + 2 * ws.len().saturating_sub(1);
                    out.extend(core::iter::repeat('-').take(total));
                    out.push('\n');
                    for r in &t.rows {
                        line(&mut out, &mut r.iter().enumerate().take(ws.len()).map(|(k, s)| (k, s.as_str())));
                    }
                }
                i += 1;
            }
            Block::Note(n) => {
                out.push_str("  ");
                out.push_str(n);
                out.push('\n');
                i += 1;
            }
        }
    }
    out
}
