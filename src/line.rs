//! Saisie d'une ligne : déplacement, historique, complétion.

use crate::complete::Completion;
use crate::term::{self, char_width, Code, Event, Key, Terminal};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

const HISTORY_MAX: usize = 2000;

#[derive(Default)]
pub struct History {
    pub entries: Vec<String>,
    path: Option<PathBuf>,
}

impl History {
    pub fn load(path: PathBuf) -> History {
        let text = fs::read(&path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let mut entries: Vec<String> = text.lines().map(String::from).collect();
        if entries.len() > HISTORY_MAX {
            entries.drain(..entries.len() - HISTORY_MAX);
            let _ = fs::write(&path, entries.join("\n") + "\n");
        }
        History { entries, path: Some(path) }
    }

    /// Une ligne vide, répétée ou commençant par une espace n'est pas retenue.
    pub fn add(&mut self, line: &str) {
        if line.trim().is_empty() || line.starts_with(' ') || self.entries.last().is_some_and(|l| l == line) {
            return;
        }
        self.entries.push(line.into());
        if let Some(p) = &self.path {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

pub enum ReadLine {
    Line(String),
    Cancelled,
    Eof,
}

enum Action {
    Redraw,
    Complete,
    ClearScreen,
    Done(ReadLine),
}

type Completer<'a> = &'a dyn Fn(&[char], usize) -> Completion;

pub struct LineEditor<'a> {
    prompt: &'a str,
    history: &'a History,
    completer: Completer<'a>,
    buf: Vec<char>,
    cursor: usize,
    /// Position dans l'historique, et texte tapé avant d'y entrer.
    hist: Option<usize>,
    draft: Vec<char>,
    /// Ligne d'écran du curseur, comptée depuis le début de l'invite.
    row: usize,
}

impl<'a> LineEditor<'a> {
    pub fn new(prompt: &'a str, history: &'a History, completer: Completer<'a>) -> Self {
        LineEditor {
            prompt,
            history,
            completer,
            buf: Vec::new(),
            cursor: 0,
            hist: None,
            draft: Vec::new(),
            row: 0,
        }
    }

    pub fn read(mut self) -> io::Result<ReadLine> {
        io::stdout().flush()?;
        // Le programme précédent a pu finir sans retour à la ligne.
        if term::cursor_column() != 0 {
            println!();
        }
        let mut term = Terminal::raw()?;
        self.draw()?;
        loop {
            let key = match term.read()? {
                Event::Key(k) => k,
                Event::Resize => {
                    self.draw()?;
                    continue;
                }
            };
            match self.handle(key) {
                Action::Redraw => {
                    if !term.has_pending_key() {
                        self.draw()?;
                    }
                }
                Action::Complete => self.complete()?,
                Action::ClearScreen => {
                    print!("\x1b[H\x1b[2J");
                    self.row = 0;
                    self.draw()?;
                }
                Action::Done(r) => {
                    self.cursor = self.buf.len();
                    self.draw()?;
                    println!("{}", if matches!(r, ReadLine::Cancelled) { "^C" } else { "" });
                    return Ok(r);
                }
            }
        }
    }

    fn handle(&mut self, k: Key) -> Action {
        let word_left = || {
            let mut i = self.cursor;
            while i > 0 && self.buf[i - 1].is_whitespace() {
                i -= 1;
            }
            while i > 0 && !self.buf[i - 1].is_whitespace() {
                i -= 1;
            }
            i
        };
        let word_right = || {
            let mut i = self.cursor;
            while i < self.buf.len() && self.buf[i].is_whitespace() {
                i += 1;
            }
            while i < self.buf.len() && !self.buf[i].is_whitespace() {
                i += 1;
            }
            i
        };
        match (k.code, k.ctrl) {
            (Code::Enter, _) => return Action::Done(ReadLine::Line(self.buf.iter().collect())),
            (Code::Char('c'), true) => return Action::Done(ReadLine::Cancelled),
            (Code::Char('d'), true) if self.buf.is_empty() => return Action::Done(ReadLine::Eof),
            (Code::Char('l'), true) => return Action::ClearScreen,
            (Code::Tab, _) => return Action::Complete,
            (Code::Left, true) => self.cursor = word_left(),
            (Code::Right, true) => self.cursor = word_right(),
            (Code::Left, _) => self.cursor = self.cursor.saturating_sub(1),
            (Code::Right, _) => self.cursor = (self.cursor + 1).min(self.buf.len()),
            (Code::Home, _) | (Code::Char('a'), true) => self.cursor = 0,
            (Code::End, _) | (Code::Char('e'), true) => self.cursor = self.buf.len(),
            (Code::Up, _) => self.browse(true),
            (Code::Down, _) => self.browse(false),
            (Code::Backspace, true) | (Code::Char('w'), true) => {
                let start = word_left();
                self.buf.drain(start..self.cursor);
                self.cursor = start;
            }
            (Code::Backspace, _) if self.cursor > 0 => {
                self.cursor -= 1;
                self.buf.remove(self.cursor);
            }
            (Code::Delete, _) | (Code::Char('d'), true) if self.cursor < self.buf.len() => {
                self.buf.remove(self.cursor);
            }
            (Code::Char('u'), true) => {
                self.buf.drain(..self.cursor);
                self.cursor = 0;
            }
            (Code::Char('k'), true) => self.buf.truncate(self.cursor),
            (Code::Esc, _) => {
                self.buf.clear();
                self.cursor = 0;
            }
            (Code::Char('v'), true) => {
                let text = term::clipboard_get().unwrap_or_default();
                let flat = text.trim_end().lines().collect::<Vec<_>>().join(" ");
                self.insert(&flat.chars().filter(|c| !c.is_control()).collect::<Vec<_>>());
            }
            (Code::Char(c), false) => self.insert(&[c]),
            _ => {}
        }
        if !matches!(k.code, Code::Up | Code::Down) {
            self.hist = None;
        }
        Action::Redraw
    }

    fn insert(&mut self, text: &[char]) {
        self.buf.splice(self.cursor..self.cursor, text.iter().copied());
        self.cursor += text.len();
    }

    /// Parcourt les entrées qui commencent par ce qui était tapé.
    fn browse(&mut self, older: bool) {
        if self.hist.is_none() {
            self.draft = self.buf.clone();
        }
        let prefix: String = self.draft.iter().collect();
        let e = &self.history.entries;
        let fits = |i: &usize| e[*i].starts_with(&prefix) && e[*i] != prefix;
        let at = self.hist.unwrap_or(e.len());
        if older {
            let Some(i) = (0..at).rev().find(fits) else { return };
            self.hist = Some(i);
            self.buf = e[i].chars().collect();
        } else {
            self.hist = (at + 1..e.len()).find(fits);
            self.buf = self.hist.map_or_else(|| self.draft.clone(), |i| e[i].chars().collect());
        }
        self.cursor = self.buf.len();
    }

    fn complete(&mut self) -> io::Result<()> {
        let c = (self.completer)(&self.buf, self.cursor);
        if let Some(text) = c.replacement {
            let text: Vec<char> = text.chars().collect();
            let end = c.start + text.len();
            self.buf.splice(c.start..self.cursor, text);
            self.cursor = end;
        } else if !c.choices.is_empty() {
            const SHOWN: usize = 100;
            let cursor = std::mem::replace(&mut self.cursor, self.buf.len());
            self.draw()?;
            self.cursor = cursor;
            println!();
            print!("{}", columns(&c.choices[..c.choices.len().min(SHOWN)], term::size().0));
            if c.choices.len() > SHOWN {
                println!("… et {} autres", c.choices.len() - SHOWN);
            }
            self.row = 0;
        }
        self.draw()
    }

    fn draw(&mut self) -> io::Result<()> {
        let cols = term::size().0;
        let prompt: Vec<char> = strip_ansi(self.prompt).chars().collect();
        let end = advance((0, 0), prompt.iter().chain(&self.buf), cols);
        let cur = advance((0, 0), prompt.iter().chain(&self.buf[..self.cursor]), cols);

        let mut s = String::from("\x1b[?25l\r");
        if self.row > 0 {
            s += &format!("\x1b[{}A", self.row);
        }
        s += "\x1b[J";
        s += self.prompt;
        s.extend(&self.buf);
        // Ligne pleine : le terminal n'est pas encore passé à la suivante.
        if end.1 == 0 && end.0 > 0 {
            s += "\r\n";
        }
        if end.0 > cur.0 {
            s += &format!("\x1b[{}A", end.0 - cur.0);
        }
        s += &format!("\x1b[{}G\x1b[?25h", cur.1 + 1);
        self.row = cur.0;
        let mut out = io::stdout().lock();
        out.write_all(s.as_bytes())?;
        out.flush()
    }
}

/// Position (ligne, colonne) après avoir écrit `text`, avec retour automatique.
fn advance<'c>(from: (usize, usize), text: impl Iterator<Item = &'c char>, cols: usize) -> (usize, usize) {
    let (mut row, mut col) = from;
    for &c in text {
        let w = char_width(c);
        if col + w > cols {
            row += 1;
            col = 0;
        }
        col += w;
    }
    if col >= cols {
        (row + 1, 0)
    } else {
        (row, col)
    }
}

pub fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            for c in it.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn text_width(s: &str) -> usize {
    strip_ansi(s).chars().map(char_width).sum()
}

/// Dispose des noms en colonnes, de haut en bas.
pub fn columns(items: &[String], width: usize) -> String {
    let cell = items.iter().map(|i| text_width(i)).max().unwrap_or(0) + 2;
    let cols = (width / cell).max(1);
    let rows = items.len().div_ceil(cols);
    let mut s = String::new();
    for r in 0..rows {
        for i in (r..items.len()).step_by(rows) {
            s += &items[i];
            if i + rows < items.len() {
                s += &" ".repeat(cell - text_width(&items[i]));
            }
        }
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &[char], _: usize) -> Completion {
        Completion::default()
    }
    fn type_in(e: &mut LineEditor, s: &str) {
        for c in s.chars() {
            e.handle(Key::new(Code::Char(c)));
        }
    }
    fn text(e: &LineEditor) -> String {
        e.buf.iter().collect()
    }

    #[test]
    fn edition() {
        let h = History::default();
        let mut e = LineEditor::new("> ", &h, &none);
        type_in(&mut e, "écho deux mots");
        e.handle(Key::ctrl('w'));
        assert_eq!(text(&e), "écho deux ");
        e.handle(Key::new(Code::Home));
        e.handle(Key::new(Code::Delete));
        assert_eq!(text(&e), "cho deux ");
        e.handle(Key { ctrl: true, ..Key::new(Code::Right) });
        e.handle(Key::ctrl('k'));
        assert_eq!(text(&e), "cho");
    }

    #[test]
    fn historique_par_prefixe() {
        let mut h = History::default();
        for l in ["git status", "ls", "git log", "git log", ""] {
            h.add(l);
        }
        assert_eq!(h.entries.len(), 3);
        let mut e = LineEditor::new("> ", &h, &none);
        type_in(&mut e, "git");
        let up = Key::new(Code::Up);
        e.handle(up);
        assert_eq!(text(&e), "git log");
        e.handle(up);
        e.handle(up);
        assert_eq!(text(&e), "git status");
        e.handle(Key::new(Code::Down));
        e.handle(Key::new(Code::Down));
        assert_eq!(text(&e), "git");
    }

    #[test]
    fn retour_automatique() {
        let c: Vec<char> = "abcde".chars().collect();
        assert_eq!(advance((0, 0), c.iter(), 5), (1, 0));
        assert_eq!(advance((0, 0), c.iter(), 3), (1, 2));
        assert_eq!(advance((0, 0), ['a', '漢'].iter(), 2), (2, 0));
    }

    #[test]
    fn colonnes() {
        let v: Vec<String> = ["a", "b", "c"].map(String::from).into();
        assert_eq!(columns(&v, 6), "a  c\nb\n");
        assert_eq!(columns(&[], 6), "");
    }
}
