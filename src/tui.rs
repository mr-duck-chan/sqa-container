use anstream::adapter::StripBytes;
use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEventKind,
        KeyModifiers, MouseEventKind,
    },
    execute,
};
use futures_util::StreamExt;
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout},
    style::Stylize,
    text::Line,
    widgets::Paragraph,
};
use std::{collections::VecDeque, io};

// shortcut: output older than this is dropped, raise it if users scroll back further.
const MAX_LINES: usize = 2000;
/// Lines moved per PgUp/PgDn or mouse wheel notch.
const STEP: usize = 3;

pub enum Key {
    Rerun,
    Pause,
    Clear,
    Quit,
    /// `true` scrolls up.
    Scroll(bool),
}

/// Program output kept as lines; a chunk may end mid-line.
#[derive(Default)]
pub struct Log {
    lines: VecDeque<Line<'static>>,
    open: bool,
    /// Lines hidden below the view; 0 follows new output.
    scroll: usize,
    /// Remembers a color code split across chunks.
    codes: StripBytes,
}

impl Log {
    pub fn push(&mut self, bytes: &[u8]) {
        // shortcut: a UTF-8 character split across chunks shows as U+FFFD.
        for piece in String::from_utf8_lossy(bytes).split_inclusive('\n') {
            // Stripped after decoding because `StripBytes` drops invalid bytes.
            let plain: Vec<u8> = self
                .codes
                .strip_next(piece.as_bytes())
                .flatten()
                .copied()
                .collect();
            // shortcut: a tab is four spaces, align it to tab stops if tables look uneven.
            let text = String::from_utf8_lossy(&plain)
                .trim_end_matches(['\n', '\r'])
                .replace('\t', "    ");
            let ended = piece.ends_with('\n');
            // A chunk with only color codes must not open an empty line.
            if text.is_empty() && !ended {
                continue;
            }
            match self.lines.back_mut() {
                Some(last) if self.open => last.push_span(text),
                _ => self.add(Line::raw(text)),
            }
            self.open = !ended;
            if ended {
                // An unfinished code must not hide the lines after it.
                self.codes = StripBytes::default();
            }
        }
    }

    /// A status line from SQA itself, shown bold.
    pub fn line(&mut self, text: &str) {
        for part in text.split('\n') {
            self.styled(Line::raw(part.to_owned()).bold());
        }
    }

    pub fn styled(&mut self, line: Line<'static>) {
        self.open = false;
        self.codes = StripBytes::default();
        self.add(line);
    }

    fn add(&mut self, line: Line<'static>) {
        // Keeps a scrolled-up view on the same lines while output arrives.
        if self.scroll > 0 {
            self.scroll += 1;
        }
        self.lines.push_back(line);
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
        }
    }

    pub fn scroll(&mut self, up: bool) {
        self.scroll = match up {
            true => self.scroll + STEP,
            false => self.scroll.saturating_sub(STEP),
        };
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The lines that fit in `rows`, `scroll` lines up from the newest.
    pub fn tail(&mut self, rows: u16) -> Paragraph<'_> {
        let rows = usize::from(rows);
        self.scroll = self.scroll.min(self.lines.len().saturating_sub(rows));
        let skip = self.lines.len().saturating_sub(rows + self.scroll);
        Paragraph::new(
            self.lines
                .iter()
                .skip(skip)
                .take(rows)
                .cloned()
                .collect::<Vec<_>>(),
        )
    }
}

/// Full-screen terminal; dropping it restores the shell.
pub struct Screen {
    terminal: DefaultTerminal,
    keys: EventStream,
    /// Whether the wheel scrolls; off leaves the terminal's own text selection working.
    mouse: bool,
}

impl Screen {
    pub fn new() -> io::Result<Self> {
        let mut screen = Self {
            terminal: ratatui::try_init()?,
            keys: EventStream::new(),
            mouse: false,
        };
        screen.toggle_mouse()?;
        Ok(screen)
    }

    fn toggle_mouse(&mut self) -> io::Result<()> {
        self.mouse = !self.mouse;
        match self.mouse {
            true => execute!(io::stdout(), EnableMouseCapture),
            false => execute!(io::stdout(), DisableMouseCapture),
        }
    }

    pub fn render(&mut self, view: impl FnOnce(&mut Frame)) -> io::Result<()> {
        self.terminal.draw(view)?;
        Ok(())
    }

    pub fn draw(&mut self, status: &str, log: &mut Log) -> io::Result<()> {
        self.render(|frame| {
            let [head, body, foot] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Fill(1),
                Constraint::Length(1),
            ])
            .areas(frame.area());
            frame.render_widget(Line::from(status).bold().reversed(), head);
            frame.render_widget(log.tail(body.height), body);
            frame.render_widget(
                Line::from("r reejecutar · p pausar/reanudar · c limpiar · rueda/RePág/AvPág desplazar · m ratón/copiar · q salir").dim(),
                foot,
            );
        })
    }

    /// Next key press; `None` for other events (such as a resize) that only need a redraw.
    /// Raw mode turns Ctrl-C into a key press instead of SIGINT, so it is reported as Esc.
    /// The mouse wheel is reported as PgUp/PgDn; `m` toggles the mouse and is not reported.
    pub async fn press(&mut self) -> io::Result<Option<KeyCode>> {
        let Some(event) = self.keys.next().await else {
            return Ok(Some(KeyCode::Esc));
        };
        let key = match event? {
            Event::Key(key) => key,
            Event::Mouse(mouse) => {
                return Ok(match mouse.kind {
                    MouseEventKind::ScrollUp => Some(KeyCode::PageUp),
                    MouseEventKind::ScrollDown => Some(KeyCode::PageDown),
                    _ => None,
                });
            }
            _ => return Ok(None),
        };
        if key.kind != KeyEventKind::Press {
            return Ok(None);
        }
        Ok(Some(match key.code {
            KeyCode::Char('m') => return self.toggle_mouse().map(|()| None),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyCode::Esc,
            code => code,
        }))
    }

    pub async fn key(&mut self) -> io::Result<Option<Key>> {
        Ok(match self.press().await? {
            Some(KeyCode::Char('q') | KeyCode::Esc) => Some(Key::Quit),
            Some(KeyCode::Char('r')) => Some(Key::Rerun),
            Some(KeyCode::Char('p')) => Some(Key::Pause),
            Some(KeyCode::Char('c')) => Some(Key::Clear),
            Some(KeyCode::PageUp) => Some(Key::Scroll(true)),
            Some(KeyCode::PageDown) => Some(Key::Scroll(false)),
            _ => None,
        })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableMouseCapture);
        ratatui::restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn text(log: &Log) -> Vec<String> {
        log.lines.iter().map(ToString::to_string).collect()
    }

    fn numbered(count: usize) -> Log {
        let mut log = Log::default();
        for n in 1..=count {
            log.push(format!("{n}\n").as_bytes());
        }
        log
    }

    /// The rows a user would see in a terminal of that size.
    fn shown(log: &mut Log, width: u16, rows: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, rows)).unwrap();
        terminal
            .draw(|frame| frame.render_widget(log.tail(rows), frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..rows)
            .map(|y| {
                let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
                row.trim_end().to_owned()
            })
            .collect()
    }

    #[test]
    fn joins_chunks_split_mid_line() {
        let mut log = Log::default();
        log.push(b"one\r\ntw");
        log.push(b"o\nthree");
        log.line("SQA: done");
        log.push(b"four\n");
        let text: Vec<String> = log.lines.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["one", "two", "three", "SQA: done", "four"]);
        log.push("x\n".repeat(MAX_LINES + 5).as_bytes());
        assert_eq!(log.lines.len(), MAX_LINES);
    }

    #[test]
    fn scrolls_and_holds_the_view() {
        let mut log = Log::default();
        log.push("x\n".repeat(30).as_bytes());
        log.scroll(true);
        log.push(b"new\n");
        assert_eq!(log.scroll, STEP + 1);
        for _ in 0..20 {
            log.scroll(true);
        }
        let _ = log.tail(5);
        assert_eq!(log.scroll, 31 - 5);
        log.scroll(false);
        assert_eq!(log.scroll, 31 - 5 - STEP);
    }

    #[test]
    fn splits_output_into_lines() {
        for (chunks, expected) in [
            (&[""][..], &[][..]),
            (&["\n"], &[""]),
            (&["a\n\n\nb"], &["a", "", "", "b"]),
            (&["a", "", "b"], &["ab"]),
            (&["a\n", "b"], &["a", "b"]),
            (&["a", "\n", "b"], &["a", "b"]),
            (&["a", "\n\n"], &["a", ""]),
            (&["a\r\nb\r\n"], &["a", "b"]),
        ] {
            let mut log = Log::default();
            for chunk in chunks {
                log.push(chunk.as_bytes());
            }
            assert_eq!(text(&log), expected, "{chunks:?}");
        }
    }

    #[test]
    fn a_crlf_split_across_chunks_still_ends_the_line() {
        let mut log = Log::default();
        log.push(b"one\r");
        log.push(b"\ntwo\r\n");
        assert_eq!(shown(&mut log, 10, 2), ["one", "two"]);
    }

    #[test]
    fn replaces_invalid_utf8() {
        let mut log = Log::default();
        log.push(b"a\xffb\n");
        assert_eq!(text(&log), ["a\u{fffd}b"]);
    }

    #[test]
    fn status_lines_never_join_program_output() {
        let mut log = Log::default();
        log.push(b"partial");
        log.line("one\ntwo");
        log.push(b"next");
        assert_eq!(text(&log), ["partial", "one", "two", "next"]);
        let bold = |line: &Line| {
            line.style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)
        };
        assert_eq!(
            log.lines.iter().map(bold).collect::<Vec<_>>(),
            [false, true, true, false]
        );
    }

    #[test]
    fn clear_resets_the_view_and_the_open_line() {
        let mut log = numbered(30);
        log.push(b"open");
        log.scroll(true);
        log.clear();
        assert_eq!(shown(&mut log, 5, 2), ["", ""]);
        log.push(b"new");
        assert_eq!(text(&log), ["new"]);
        assert_eq!(log.scroll, 0);
    }

    #[test]
    fn shows_the_newest_lines_that_fit() {
        for (lines, expected) in [
            (0, ["", "", ""]),
            (2, ["1", "2", ""]),
            (3, ["1", "2", "3"]),
            (9, ["7", "8", "9"]),
        ] {
            assert_eq!(shown(&mut numbered(lines), 5, 3), expected, "{lines}");
        }
        // A terminal too small for the log must not panic.
        let _ = numbered(3).tail(0);
    }

    #[test]
    fn scrolls_within_the_log() {
        let mut log = numbered(10);
        log.scroll(false);
        assert_eq!(shown(&mut log, 5, 4), ["7", "8", "9", "10"]);
        log.scroll(true);
        assert_eq!(shown(&mut log, 5, 4), ["4", "5", "6", "7"]);
        // New output does not move what the user is reading.
        log.push(b"11\n");
        log.line("12");
        assert_eq!(shown(&mut log, 5, 4), ["4", "5", "6", "7"]);
        // Finishing an open line adds no row, so it does not move it either.
        log.push(b"13");
        log.push(b" end\n");
        assert_eq!(shown(&mut log, 9, 4), ["4", "5", "6", "7"]);
        for _ in 0..9 {
            log.scroll(true);
        }
        assert_eq!(shown(&mut log, 5, 4), ["1", "2", "3", "4"]);
        // One step down moves right away: the extra steps up were not saved.
        log.scroll(false);
        assert_eq!(shown(&mut log, 5, 4), ["4", "5", "6", "7"]);
        for _ in 0..9 {
            log.scroll(false);
        }
        assert_eq!(shown(&mut log, 6, 4), ["10", "11", "12", "13 end"]);
        // A view larger than the log shows it whole, whatever the scroll was.
        log.scroll(true);
        assert_eq!(shown(&mut log, 5, 20)[0], "1");
        assert_eq!(log.scroll, 0);
    }

    #[test]
    fn a_scrolled_view_survives_dropping_old_lines() {
        let mut log = numbered(MAX_LINES);
        log.scroll(true);
        let before = shown(&mut log, 6, 3);
        for _ in 0..10 {
            log.push(b"new\n");
        }
        assert_eq!(log.lines.len(), MAX_LINES);
        assert_eq!(shown(&mut log, 6, 3), before);
        // Once the lines being read are gone, the oldest ones left are shown.
        log.push("late\n".repeat(MAX_LINES).as_bytes());
        assert_eq!(shown(&mut log, 6, 3), ["late"; 3]);
        assert_eq!(log.scroll, MAX_LINES - 3);
    }

    #[test]
    fn cuts_long_lines_at_the_edge() {
        let mut log = Log::default();
        log.push("ñandú y más\nfin\n".as_bytes());
        assert_eq!(shown(&mut log, 5, 2), ["ñandú", "fin"]);
    }

    #[test]
    fn shows_tabs_as_space_and_hides_color_codes() {
        for (raw, expected) in [
            ("a\tb\n", &["a", "b"][..]),
            ("\x1b[31mred\x1b[0m\n", &["red"]),
        ] {
            let mut log = Log::default();
            log.push(raw.as_bytes());
            let row = shown(&mut log, 20, 1).remove(0);
            let words: Vec<&str> = row.split_whitespace().collect();
            assert_eq!(words, expected, "{raw:?}");
        }
    }

    #[test]
    fn hides_codes_split_across_chunks() {
        let mut log = Log::default();
        for chunk in ["a\x1b[3", "1mred\x1b", "[0m", "\tb\n"] {
            log.push(chunk.as_bytes());
        }
        assert_eq!(text(&log), ["ared    b"]);
        // Codes alone add no row, not even an empty one.
        log.push(b"\x1b[0m");
        assert_eq!(text(&log), ["ared    b"]);
    }

    #[test]
    fn an_unfinished_code_hides_only_its_line() {
        let mut log = Log::default();
        log.push(b"\x1b]0;title\none\n");
        log.push(b"\x1b[31\n");
        log.push(b"two\n\x1b]0;title");
        log.line("SQA: done");
        log.push(b"three\n");
        assert_eq!(text(&log), ["", "one", "", "two", "SQA: done", "three"]);
    }
}
