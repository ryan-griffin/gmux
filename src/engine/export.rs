use super::{Engine, gmux_engine_export};
use anyhow::Context as _;
use anyhow::{Result, bail, ensure};
use gmux_protocol::transport::MAX_PASTE;

impl Engine {
    pub(crate) fn read_rows(
        &mut self,
        ansi: bool,
        start: Option<u32>,
        end: Option<u32>,
    ) -> Result<String> {
        self.snapshot()?;
        let scroll = self.frame.scrollback;
        let (first, last) = if start.is_none() && end.is_none() {
            (
                scroll.offset,
                scroll.offset + u64::from(self.frame.rows) - 1,
            )
        } else {
            (
                u64::from(start.unwrap_or(0)),
                end.map(u64::from).unwrap_or(scroll.total - 1),
            )
        };
        ensure!(
            first <= last && last < scroll.total,
            "Invalid retained row range"
        );
        let cols = u64::from(self.frame.cols);
        self.export_range(first * cols, (last + 1) * cols - 1, ansi, false)
    }

    pub(super) fn export_range(
        &self,
        start: u64,
        end: u64,
        ansi: bool,
        unwrap: bool,
    ) -> Result<String> {
        ensure!(
            end - start < MAX_PASTE as u64,
            "Terminal export exceeds the cell limit"
        );
        ensure!(!self.mode(2026), "Terminal update in progress");
        let bytes = Self::formatted_bytes(MAX_PASTE, |write, ud| unsafe {
            gmux_engine_export(self.raw.as_ptr(), start, end, ansi, unwrap, write, ud)
        })?;
        if ansi {
            styled_text(&bytes)
        } else {
            Ok(String::from_utf8(bytes)?)
        }
    }
}

const RESET: &str = "\x1b[0m";

// Ghostty VT also encodes links and restores blank cells with cursor movement.
// Keep only SGR, expanding gaps into spaces so replay never moves over existing text.
fn styled_text(mut input: &[u8]) -> Result<String> {
    if input.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::with_capacity((input.len() + 2 * RESET.len()).min(MAX_PASTE));
    if !input.starts_with(RESET.as_bytes()) {
        out.push_str(RESET);
    }
    // Ghostty starts each style with a reset followed by contiguous SGR codes.
    let mut style = out.len()..out.len();
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix(b"\x1b]8;") {
            let Some(stop) = rest.windows(2).position(|s| s == b"\x1b\\") else {
                bail!("Unterminated terminal link")
            };
            input = &rest[stop + 2..];
        } else if let Some(rest) = input.strip_prefix(b"\x1b[") {
            let n = rest
                .iter()
                .take_while(|b| b.is_ascii_digit() || matches!(b, b';' | b':'))
                .count();
            let params = std::str::from_utf8(&rest[..n])?;
            let Some((sequence, next)) = input.split_at_checked(n + 3) else {
                bail!("Unterminated terminal escape")
            };
            input = next;
            match rest[n] {
                b'm' => {
                    out.push_str(std::str::from_utf8(sequence)?);
                    if sequence == RESET.as_bytes() {
                        style.start = out.len();
                    }
                    style.end = out.len();
                }
                b'X' | b'C' => {
                    // ECH + CUF preserves the erased background. Bare CUF
                    // skips untouched cells, even within a run of one style.
                    let erased = rest[n] == b'X';
                    if erased {
                        input = input
                            .strip_prefix(&sequence[..sequence.len() - 1])
                            .and_then(|tail| tail.strip_prefix(b"C"))
                            .context("Unpaired terminal erase")?;
                    }
                    let reset = !erased && !style.is_empty();
                    if reset {
                        out.push_str(RESET);
                    }
                    let spaces = params.parse::<u16>()?;
                    ensure!(
                        out.len() + usize::from(spaces) <= MAX_PASTE,
                        "Terminal export too large"
                    );
                    out.extend(std::iter::repeat_n(' ', spaces.into()));
                    if reset {
                        if let Some(next) = input.strip_prefix(RESET.as_bytes()) {
                            input = next;
                            style = out.len()..out.len();
                        } else {
                            out.extend_from_within(style.clone());
                        }
                    }
                }
                _ => bail!("Unexpected terminal escape"),
            }
        } else if let Some(rest) = input.strip_prefix(b"\r\n") {
            out.push('\n');
            input = rest;
        } else {
            let n = input
                .iter()
                .position(|b| *b < 32 || *b == 127)
                .unwrap_or(input.len());
            ensure!(n > 0, "Unexpected terminal control");
            let text = std::str::from_utf8(&input[..n])?;
            ensure!(
                !text.chars().any(char::is_control),
                "Unexpected terminal control"
            );
            out.push_str(text);
            input = &input[n..];
        }
        ensure!(out.len() <= MAX_PASTE, "Terminal export too large");
    }
    if !out.ends_with(RESET) {
        out.push_str(RESET)
    }
    ensure!(out.len() <= MAX_PASTE, "Terminal export too large");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_rows_preserve_soft_wraps_styles_and_graphemes_without_replaying_controls() {
        let mut engine = Engine::new().unwrap();
        engine.resize(8, 3, 8, 16).unwrap();
        engine.write(
            concat!(
                "\x1b[1;31;48;2;11;22;33m界é123456\x1b[0m\r\n",
                "\x1b]8;id=a;https://example.com\x07link\x1b]8;;\x07",
                "\x1b]52;c;YWJj\x07\x1b]2;secret\x07\x1b[?2004h\r\nlast"
            )
            .as_bytes(),
        );
        engine
            .select(
                (0, 2),
                (3, 2),
                gmux_protocol::transport::SelectionMode::Cell,
            )
            .unwrap();
        let text = engine.read_rows(true, Some(0), None).unwrap();
        let style = "\x1b[0m\x1b[1m\x1b[38;5;1m\x1b[48;2;11;22;33m";
        let visible = format!("{style}6{RESET}\nlink\nlast{RESET}");
        assert_eq!(text, format!("{style}界é12345{RESET}\n{visible}"));
        assert_eq!(
            engine.read_rows(false, Some(0), Some(1)).unwrap(),
            "界é12345\n6"
        );
        assert_eq!(engine.copy().unwrap(), "link");
        assert!(engine.read_rows(true, Some(1), Some(0)).is_err());
        assert!(engine.read_rows(true, None, Some(u32::MAX)).is_err());
        assert_eq!(engine.read_rows(true, None, None).unwrap(), visible);
    }

    #[test]
    fn styled_gaps_and_command_wraps() {
        let mut engine = Engine::new().unwrap();
        engine.resize(8, 4, 8, 16).unwrap();
        engine.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07a\x1b[3C\x1b[4:3mbcdefg\x1b[0m\r\n\x1b]133;D;0\x07");
        let output = engine
            .command_output(None, gmux_protocol::control::OutputFormat::Ansi)
            .unwrap();
        assert_eq!(output.text, "\x1b[0ma   \x1b[0m\x1b[4:3mbcdefg\x1b[0m");
        engine.write(b"\x1bc\x1b[44m\x1b[3X\x1b[3C\x1b[0mX");
        assert_eq!(
            engine.read_rows(true, None, None).unwrap(),
            "\x1b[0m\x1b[48;5;4m   \x1b[0mX\x1b[0m"
        );
    }

    #[test]
    fn unwritten_gaps_use_the_default_background_even_between_matching_styles() {
        let mut engine = Engine::new().unwrap();
        engine.resize(16, 2, 8, 16).unwrap();
        engine.write(b"\x1b[41mA\x1b[0m\x1b[4CB\x1b[41mC\x1b[2CD");
        let red = "\x1b[0m\x1b[48;5;1m";
        assert_eq!(
            engine.read_rows(true, None, None).unwrap(),
            format!("{red}A{RESET}    B{red}C{RESET}  \x1b[48;5;1mD{RESET}")
        );
    }

    #[test]
    fn unexpected_controls_and_oversized_expansions_fail_closed() {
        for raw in [
            "\x1b[2J",
            "\x1b[3X\x1b[2C",
            "\x1b[>4;2m",
            "\x1b]8;;bad",
            "\x1b]52;c;YWJj\x07",
            "\u{9b}2J",
            "\x07",
            "\r",
        ] {
            assert!(styled_text(raw.as_bytes()).is_err());
        }
        assert!(styled_text(&b"\x1b[65535C".repeat(65)).is_err());
    }
}
