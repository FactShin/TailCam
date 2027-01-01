//! How the commands print: check marks, tables, and values written the way
//! 1.x wrote them.
//!
//! 1.x printed through the `rich` library: colour on a terminal, plain text
//! into a pipe, and tables in a heavy-headed box. The same three properties
//! are kept here so the output reads the same and scripts see no escape codes.

use std::io::IsTerminal;
use std::process::ExitCode;

/// One line to a writer. A failed write is ignored on purpose: a reader that
/// closed the pipe (`tailcam status | head -1`) is not an error, and
/// `println!` would panic on it.
macro_rules! say {
    ($out:expr) => {{
        let _ = writeln!($out);
    }};
    ($out:expr, $($arg:tt)*) => {{
        let _ = writeln!($out, $($arg)*);
    }};
}
pub(crate) use say;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paint {
    Green,
    Red,
    Yellow,
    Cyan,
    Dim,
    Bold,
    BoldCyan,
}

/// Whether to colour. Text is never changed, only wrapped in escape codes.
#[derive(Clone, Copy, Debug)]
pub struct Style {
    ansi: bool,
}

impl Style {
    /// No colour, whatever the output is.
    #[cfg(test)]
    pub const PLAIN: Self = Self { ansi: false };

    /// Colour for standard output when it is a terminal that will understand
    /// it. Not on Windows: a console there shows escape codes as text unless
    /// the program first switches it into virtual-terminal mode.
    pub fn for_stdout() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        let dumb = std::env::var("TERM").is_ok_and(|term| term == "dumb");
        Self { ansi: cfg!(unix) && std::io::stdout().is_terminal() && !no_color && !dumb }
    }

    pub fn paint(self, paint: Paint, text: &str) -> String {
        if !self.ansi || text.is_empty() {
            return text.to_string();
        }
        let code = match paint {
            Paint::Green => "32",
            Paint::Red => "31",
            Paint::Yellow => "33",
            Paint::Cyan => "36",
            Paint::Dim => "2",
            Paint::Bold => "1",
            Paint::BoldCyan => "1;36",
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

fn marked(style: Style, paint: Paint, mark: &str, label: &str, detail: &str) -> String {
    let mut line = format!("{} {label}", style.paint(paint, mark));
    if !detail.is_empty() {
        line.push_str("  ");
        line.push_str(&style.paint(Paint::Dim, detail));
    }
    line
}

/// A check that passed.
pub fn ok(style: Style, label: &str, detail: &str) -> String {
    marked(style, Paint::Green, "✓", label, detail)
}

/// A check that failed.
pub fn bad(style: Style, label: &str, detail: &str) -> String {
    marked(style, Paint::Red, "✗", label, detail)
}

/// Something optional that is absent: neither a pass nor a failure.
pub fn note(style: Style, label: &str, detail: &str) -> String {
    marked(style, Paint::Dim, "·", label, detail)
}

pub struct Cell {
    text: String,
    paint: Option<Paint>,
}

impl Cell {
    pub fn painted(text: impl Into<String>, paint: Paint) -> Self {
        Self { text: text.into(), paint: Some(paint) }
    }
}

impl<T: Into<String>> From<T> for Cell {
    fn from(text: T) -> Self {
        Self { text: text.into(), paint: None }
    }
}

/// A table in the frame `rich` draws by default: a centred title, a heavy
/// header, light rows. Columns are as wide as their widest cell; nothing is
/// wrapped.
pub struct Table {
    title: &'static str,
    /// Header text, and whether the column is right-aligned.
    columns: Vec<(&'static str, bool)>,
    rows: Vec<Vec<Cell>>,
}

impl Table {
    pub fn new(title: &'static str, columns: &[&'static str]) -> Self {
        Self {
            title,
            columns: columns.iter().map(|name| (*name, false)).collect(),
            rows: Vec::new(),
        }
    }

    pub fn right_align(mut self, column: usize) -> Self {
        if let Some((_, right)) = self.columns.get_mut(column) {
            *right = true;
        }
        self
    }

    pub fn row(&mut self, cells: Vec<Cell>) {
        self.rows.push(cells);
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The lines of the table, without a trailing newline.
    pub fn render(&self, style: Style) -> String {
        // A line break inside a cell would tear the frame.
        let flat = |text: &str| text.replace(['\n', '\r'], " ");
        let width = |text: &str| text.chars().count();
        let widths: Vec<usize> = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, (header, _))| {
                self.rows
                    .iter()
                    .filter_map(|row| row.get(index))
                    .map(|cell| width(&flat(&cell.text)))
                    .fold(width(header), usize::max)
            })
            .collect();
        let rule = |left: &str, fill: &str, joint: &str, right: &str| {
            let spans: Vec<String> = widths.iter().map(|w| fill.repeat(w + 2)).collect();
            format!("{left}{}{right}", spans.join(joint))
        };
        let padded = |index: usize, text: &str, paint: Option<Paint>| {
            let gap = " ".repeat(widths[index].saturating_sub(width(text)));
            let shown = paint.map_or_else(|| text.to_string(), |paint| style.paint(paint, text));
            if self.columns[index].1 {
                format!(" {gap}{shown} ")
            } else {
                format!(" {shown}{gap} ")
            }
        };

        let total = widths.iter().sum::<usize>() + 3 * widths.len() + 1;
        let spare = total.saturating_sub(width(self.title));
        let mut lines = vec![format!(
            "{}{}{}",
            " ".repeat(spare / 2),
            style.paint(Paint::Bold, self.title),
            " ".repeat(spare - spare / 2)
        )];
        lines.push(rule("┏", "━", "┳", "┓"));
        let headers: Vec<String> = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, (header, _))| padded(index, header, Some(Paint::BoldCyan)))
            .collect();
        lines.push(format!("┃{}┃", headers.join("┃")));
        lines.push(rule("┡", "━", "╇", "┩"));
        for row in &self.rows {
            let cells: Vec<String> = (0..self.columns.len())
                .map(|index| match row.get(index) {
                    Some(cell) => padded(index, &flat(&cell.text), cell.paint),
                    None => padded(index, "", None),
                })
                .collect();
            lines.push(format!("│{}│", cells.join("│")));
        }
        lines.push(rule("└", "─", "┴", "┘"));
        lines.join("\n")
    }
}

/// `True` or `False`, as Python prints a bool.
pub fn py_bool(value: bool) -> &'static str {
    if value {
        "True"
    } else {
        "False"
    }
}

/// A string as Python's `repr` writes it: single quotes unless the text has
/// a single quote and no double quote.
pub fn py_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..=0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// A list of strings as Python prints one: `['capture', 'storage']`.
pub fn py_list(values: &[String]) -> String {
    let items: Vec<String> = values.iter().map(|value| py_repr(value)).collect();
    format!("[{}]", items.join(", "))
}

/// A float as Python prints one: a whole number keeps its `.0`.
pub fn py_float(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

/// A value clap accepted and the command then refused, reported the way 1.x
/// reported a bad option, with exit status 2.
pub fn usage_error(command: &str, message: &str) -> ExitCode {
    use std::io::Write;
    let mut err = std::io::stderr();
    say!(err, "Usage: tailcam {command} [OPTIONS]");
    say!(err, "Try 'tailcam {command} --help' for help.");
    say!(err);
    say!(err, "Error: Invalid value: {message}");
    ExitCode::from(2)
}

/// Turn what a command returned into the process exit status. `Err` is a
/// failure the command could not get past, such as a config file that does
/// not load: the reason goes to standard error and the status is 1.
pub fn finish(result: Result<u8, String>) -> ExitCode {
    use std::io::Write;
    match result {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            say!(std::io::stderr(), "{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_is_drawn_in_the_frame_one_x_used() {
        let mut table = Table::new("Tailnet nodes", &["Host", "Role", "Cameras"]).right_align(2);
        table.row(vec!["hub".into(), "local".into(), "1".into()]);
        table.row(vec!["cam.tail.ts.net".into(), Cell::painted("peer", Paint::Green), "12".into()]);
        // Compared with what rich prints for the same table.
        let expected = "\
\x20           Tailnet nodes            \n\
┏━━━━━━━━━━━━━━━━━┳━━━━━━━┳━━━━━━━━━┓\n\
┃ Host            ┃ Role  ┃ Cameras ┃\n\
┡━━━━━━━━━━━━━━━━━╇━━━━━━━╇━━━━━━━━━┩\n\
│ hub             │ local │       1 │\n\
│ cam.tail.ts.net │ peer  │      12 │\n\
└─────────────────┴───────┴─────────┘";
        assert_eq!(table.render(Style::PLAIN), expected);
    }

    #[test]
    fn an_empty_table_still_has_its_header() {
        let table = Table::new("Plugins", &["Plugin", "Kind"]);
        assert!(table.is_empty());
        assert_eq!(
            table.render(Style::PLAIN),
            "     Plugins     \n┏━━━━━━━━┳━━━━━━┓\n┃ Plugin ┃ Kind ┃\n┡━━━━━━━━╇━━━━━━┩\n└────────┴──────┘"
        );
    }

    #[test]
    fn colour_wraps_text_without_changing_the_layout() {
        let mut table = Table::new("T", &["A"]);
        table.row(vec![Cell::painted("yes", Paint::Green)]);
        let coloured = table.render(Style { ansi: true });
        assert!(coloured.contains("│ \x1b[32myes\x1b[0m │"), "{coloured:?}");
        assert_eq!(ok(Style::PLAIN, "Host", "generic"), "✓ Host  generic");
        assert_eq!(bad(Style::PLAIN, "Tailscale", ""), "✗ Tailscale");
        assert_eq!(note(Style { ansi: true }, "x", "y"), "\x1b[2m·\x1b[0m x  \x1b[2my\x1b[0m");
    }

    #[test]
    fn values_are_written_as_python_writes_them() {
        assert_eq!(py_bool(true), "True");
        assert_eq!(py_list(&[]), "[]");
        assert_eq!(
            py_list(&["capture".to_string(), "storage".to_string()]),
            "['capture', 'storage']"
        );
        // The same strings through Python's repr().
        assert_eq!(py_repr("b'c"), "\"b'c\"");
        assert_eq!(py_repr("d\"e"), "'d\"e'");
        assert_eq!(py_repr("f'\"g"), "'f\\'\"g'");
        assert_eq!(py_repr("x\ny\ttab"), "'x\\ny\\ttab'");
        assert_eq!(py_repr("é\u{7f}\u{a0}"), "'é\\x7f\\xa0'");
        assert_eq!(py_float(16.0), "16.0");
        assert_eq!(py_float(15.71), "15.71");
        assert_eq!(py_float(0.5), "0.5");
    }
}
