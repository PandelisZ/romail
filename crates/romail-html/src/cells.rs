//! A workaround for litehtml's table layout: spare width in a table wider
//! than its content goes to its auto-width columns in proportion to how
//! much each can shrink (`max_width - min_width`, `table_grid::
//! distribute_width`). When none can (every cell one word or one image,
//! as in the navigation bars of marketing mail), litehtml gives all of it
//! to the **last** column, so "MEN WOMEN KIDS GEAR SALE" bunches up on the
//! left. Browsers share it out (in proportion to the content widths).
//!
//! [`spread_cells`] gives each cell of such a row an equal percentage
//! width, which litehtml honours: in a table with a width of its own, a
//! row of at least two cells, none with a width or `colspan`, each holding
//! one unbreakable item and no nested table.

use crate::prepare::{attribute_value, decode_entities, find_ignore_case, tag_end, tag_name};

struct Cell {
    /// Where ` width="…"` goes: after the tag name.
    insert_at: usize,
    text: String,
    /// It holds a table or an explicit line break.
    complex: bool,
}

#[derive(Default)]
struct Row {
    cells: Vec<Cell>,
    /// No cell has a width or spans columns.
    eligible: bool,
}

struct Table {
    /// The table has a width of its own (otherwise it is as wide as its
    /// content and has no spare width).
    sized: bool,
    row: Option<Row>,
}

/// Each row that would bunch up (module docs): `(insert_at, cell count)`.
fn rows_to_spread(html: &str) -> Vec<(usize, usize)> {
    let bytes = html.as_bytes();
    let mut tables: Vec<Table> = Vec::new();
    let mut spread = Vec::new();
    let finish = |table: &mut Table, spread: &mut Vec<(usize, usize)>| {
        let Some(row) = table.row.take() else {
            return;
        };
        let unbreakable = |cell: &Cell| {
            let text = decode_entities(&cell.text);
            !cell.complex && !text.trim().contains(|c: char| c.is_ascii_whitespace())
        };
        if table.sized && row.eligible && row.cells.len() >= 2 && row.cells.iter().all(unbreakable)
        {
            let count = row.cells.len();
            spread.extend(row.cells.iter().map(|cell| (cell.insert_at, count)));
        }
    };
    let mut at = 0;
    while let Some(offset) = html[at..].find('<') {
        let start = at + offset;
        // Text before this tag belongs to the innermost open cell.
        if let Some(cell) = tables
            .last_mut()
            .and_then(|table| table.row.as_mut())
            .and_then(|row| row.cells.last_mut())
        {
            cell.text.push_str(&html[at..start]);
        }
        let rest = &html[start..];
        if rest.starts_with("<!--") {
            at = rest.find("-->").map_or(html.len(), |end| start + end + 3);
            continue;
        }
        let Some(end) = tag_end(bytes, start) else {
            break;
        };
        let inner = &html[start + 1..end];
        let closing = inner.starts_with('/');
        let name = tag_name(inner.trim_start_matches('/')).to_ascii_lowercase();
        let attributes = &html[(start + 1 + usize::from(closing) + name.len()).min(end)..end];
        if !closing
            && let Some(raw) = ["style", "script", "title", "textarea", "xmp"]
                .iter()
                .find(|raw| name == **raw)
        {
            let close = format!("</{raw}");
            at = find_ignore_case(&html[end..], &close).map_or(html.len(), |i| end + i);
            continue;
        }
        let current_cell = |tables: &mut Vec<Table>| {
            tables
                .last_mut()
                .and_then(|table| table.row.as_mut())
                .and_then(|row| row.cells.last_mut())
                .map(|cell| cell.complex = true)
        };
        match (closing, name.as_str()) {
            (false, "table") => {
                current_cell(&mut tables);
                let width =
                    attribute_value(attributes, "width").is_some_and(|(v, _)| !v.is_empty());
                let styled = attribute_value(attributes, "style").is_some_and(|(style, _)| {
                    style
                        .to_ascii_lowercase()
                        .split(';')
                        .any(|declaration| declaration.trim_start().starts_with("width"))
                });
                tables.push(Table {
                    sized: width || styled,
                    row: None,
                });
            }
            (true, "table") => {
                if let Some(mut table) = tables.pop() {
                    finish(&mut table, &mut spread);
                }
            }
            (false, "tr") => {
                if let Some(table) = tables.last_mut() {
                    finish(table, &mut spread);
                    table.row = Some(Row {
                        cells: Vec::new(),
                        eligible: true,
                    });
                }
            }
            (true, "tr") => {
                if let Some(table) = tables.last_mut() {
                    finish(table, &mut spread);
                }
            }
            (false, "td" | "th") => {
                if let Some(row) = tables.last_mut().and_then(|table| table.row.as_mut()) {
                    let sized = attribute_value(attributes, "width").is_some()
                        || attribute_value(attributes, "colspan")
                            .is_some_and(|(span, _)| span.trim() != "1")
                        || attribute_value(attributes, "style")
                            .is_some_and(|(style, _)| style.to_ascii_lowercase().contains("width"));
                    if sized {
                        row.eligible = false;
                    }
                    row.cells.push(Cell {
                        insert_at: start + 1 + name.len(),
                        text: String::new(),
                        complex: false,
                    });
                }
            }
            (false, "br" | "p" | "div" | "ul" | "ol") => {
                current_cell(&mut tables);
            }
            _ => {}
        }
        at = end + 1;
    }
    spread
}

/// Give the cells of rows litehtml would bunch up equal widths (module
/// docs).
pub fn spread_cells(html: &str) -> String {
    let spread = rows_to_spread(html);
    if spread.is_empty() {
        return html.to_owned();
    }
    let mut out = String::with_capacity(html.len() + spread.len() * 16);
    let mut copied = 0;
    for (insert_at, count) in spread {
        out.push_str(&html[copied..insert_at]);
        let percent = 100. / count as f64;
        out.push_str(&format!(
            " width=\"{}%\"",
            (percent * 1000.).floor() / 1000.
        ));
        copied = insert_at;
    }
    out.push_str(&html[copied..]);
    out
}
