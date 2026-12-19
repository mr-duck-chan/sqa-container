use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::{
    DefaultTerminal,
    layout::{Constraint, Layout},
    style::Stylize,
    text::Line,
    widgets::Paragraph,
};
use std::{collections::VecDeque, io};

// shortcut: older output is dropped, add scrollback if users need to scroll up.
const MAX_LINES: usize = 2000;

pub enum Key {
    Rerun,
    Pause,
    Clear,
    Quit,
}

/// Program output kept as lines; a chunk may end mid-line.
#[derive(Default)]
pub struct Log {
    lines: VecDeque<String>,
    open: bool,
}

impl Log {
    pub fn push(&mut self, bytes: &[u8]) {
        // shortcut: a UTF-8 character split across chunks shows as U+FFFD.
        for piece in String::from_utf8_lossy(bytes).split_inclusive('\n') {
            let text = piece.trim_end_matches(['\n', '\r']);
            match self.lines.back_mut() {
                Some(last) if self.open => last.push_str(text),
                _ => self.lines.push_back(text.into()),
            }
            self.open = !piece.ends_with('\n');
        }
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
        }
    }

    pub fn line(&mut self, text: &str) {
        self.open = false;
        self.push(format!("{text}\n").as_bytes());
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Full-screen terminal; dropping it restores the shell.
pub struct Screen {
    terminal: DefaultTerminal,
    keys: EventStream,
}

impl Screen {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            terminal: ratatui::try_init()?,
            keys: EventStream::new(),
        })
    }

    pub fn draw(&mut self, status: &str, log: &Log) -> io::Result<()> {
        self.terminal.draw(|frame| {
            let [head, body, foot] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Fill(1),
                Constraint::Length(1),
            ])
            .areas(frame.area());
            frame.render_widget(Line::from(status).bold().reversed(), head);
            let skip = log.lines.len().saturating_sub(body.height.into());
            let lines: Vec<Line> = log
                .lines
                .iter()
                .skip(skip)
                .map(|l| Line::raw(l.as_str()))
                .collect();
            frame.render_widget(Paragraph::new(lines), body);
            frame.render_widget(
                Line::from("r reejecutar · p pausar/reanudar · c limpiar · q salir").dim(),
                foot,
            );
        })?;
        Ok(())
    }

    /// Next key press; `None` for other events (such as a resize) that only need a redraw.
    pub async fn key(&mut self) -> io::Result<Option<Key>> {
        let Some(event) = self.keys.next().await else {
            return Ok(Some(Key::Quit));
        };
        let Event::Key(key) = event? else {
            return Ok(None);
        };
        if key.kind != KeyEventKind::Press {
            return Ok(None);
        }
        // Raw mode turns Ctrl-C into a key press instead of SIGINT.
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        Ok(match key.code {
            KeyCode::Char('c') if ctrl => Some(Key::Quit),
            KeyCode::Char('q') | KeyCode::Esc => Some(Key::Quit),
            KeyCode::Char('r') => Some(Key::Rerun),
            KeyCode::Char('p') => Some(Key::Pause),
            KeyCode::Char('c') => Some(Key::Clear),
            _ => None,
        })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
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
        assert_eq!(log.lines, ["one", "two", "three", "SQA: done", "four"]);
        log.push("x\n".repeat(MAX_LINES + 5).as_bytes());
        assert_eq!(log.lines.len(), MAX_LINES);
    }
}
