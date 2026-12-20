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
}

impl Log {
    pub fn push(&mut self, bytes: &[u8]) {
        // shortcut: a UTF-8 character split across chunks shows as U+FFFD.
        for piece in String::from_utf8_lossy(bytes).split_inclusive('\n') {
            let text = piece.trim_end_matches(['\n', '\r']).to_owned();
            match self.lines.back_mut() {
                Some(last) if self.open => last.push_span(text),
                _ => self.add(Line::raw(text)),
            }
            self.open = !piece.ends_with('\n');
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
}
