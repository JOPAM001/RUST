//! Éditeur de texte plein écran.
//!
//! `Editor` est une machine à états sans accès au terminal : `handle` reçoit une
//! touche, `render` renvoie l'image à écrire. `run` les relie à la console.

use crate::highlight::{self, highlight, Language, Style};
use crate::term::{self, char_width, Code, Event, Key, Terminal};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const TAB: usize = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Pos {
    y: usize,
    x: usize,
}

/// Remplacement de `removed` par `inserted` à partir de `at`.
struct Change {
    at: Pos,
    removed: String,
    inserted: String,
    before: Pos,
    after: Pos,
    /// Les changements d'un même groupe s'annulent ensemble.
    group: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Then {
    Stay,
    Quit,
}

#[derive(Clone, PartialEq)]
enum Ask {
    Find { origin: Pos },
    ReplaceWhat,
    ReplaceWith { what: String },
    Goto,
    SaveAs(Then),
    Overwrite(PathBuf, Then),
    SaveBeforeQuit,
}

struct Prompt {
    ask: Ask,
    input: Vec<char>,
}

pub struct Editor {
    lines: Vec<Vec<char>>,
    path: Option<PathBuf>,
    /// Date du fichier à la dernière lecture ou écriture.
    disk_time: Option<SystemTime>,
    crlf: bool,
    bom: bool,
    lang: Option<&'static Language>,

    cur: Pos,
    /// Autre extrémité de la sélection.
    anchor: Option<Pos>,
    /// Colonne visée par les déplacements verticaux.
    goal: Option<usize>,
    top: usize,
    left: usize,
    page: usize,

    undo: Vec<Change>,
    redo: Vec<Change>,
    group: u64,
    /// Vrai tant que la frappe continue le même groupe.
    typing: bool,
    /// Taille de `undo` à l'enregistrement ; `None` si cet état est perdu.
    saved: Option<usize>,

    search: String,
    clip: String,
    system_clip: bool,
    prompt: Option<Prompt>,
    message: String,
    /// `blocks[y]` : la ligne y commence dans un commentaire de bloc.
    blocks: Vec<bool>,
    quit: bool,
}

const HELP: &str = "^S enregistrer  ^Q quitter  ^F chercher  ^R remplacer  ^Z/^Y annuler/rétablir  ^G ligne";

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

impl Editor {
    fn new() -> Editor {
        Editor {
            lines: vec![vec![]],
            path: None,
            disk_time: None,
            crlf: true,
            bom: false,
            lang: None,
            cur: Pos::default(),
            anchor: None,
            goal: None,
            top: 0,
            left: 0,
            page: 10,
            undo: vec![],
            redo: vec![],
            group: 0,
            typing: false,
            saved: Some(0),
            search: String::new(),
            clip: String::new(),
            system_clip: true,
            prompt: None,
            message: HELP.into(),
            blocks: vec![false],
            quit: false,
        }
    }

    pub fn open(path: Option<&Path>) -> io::Result<Editor> {
        let mut e = Editor::new();
        let Some(p) = path else { return Ok(e) };
        // Absolu : un « cd » ou un lecteur changé n'égarera pas l'enregistrement.
        let p = std::path::absolute(p)?;
        if p.is_dir() {
            return Err(io::Error::other(format!("{} est un dossier", p.display())));
        }
        match fs::read(&p) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).map_err(|_| {
                    io::Error::other(format!("{} n'est pas un texte UTF-8 : refus de l'ouvrir pour ne pas l'abîmer", p.display()))
                })?;
                e.disk_time = mtime(&p);
                e.load(&text);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => e.message = "Nouveau fichier".into(),
            Err(err) => return Err(io::Error::new(err.kind(), format!("{} : {err}", p.display()))),
        }
        e.lang = highlight::detect(&p);
        e.path = Some(p);
        Ok(e)
    }

    fn load(&mut self, text: &str) {
        let body = text.strip_prefix('\u{feff}');
        self.bom = body.is_some();
        let body = body.unwrap_or(text);
        // CRLF seulement si toutes les lignes le sont ; sinon les \r restent dans
        // le texte et le fichier est réécrit à l'identique.
        let newlines = body.matches('\n').count();
        self.crlf = newlines == body.matches("\r\n").count() && (newlines > 0 || body.is_empty());
        let sep = if self.crlf { "\r\n" } else { "\n" };
        self.lines = body.split(sep).map(|l| l.chars().collect()).collect();
        self.blocks = vec![false];
    }

    fn contents(&self) -> String {
        let sep = if self.crlf { "\r\n" } else { "\n" };
        let mut s = String::new();
        if self.bom {
            s.push('\u{feff}');
        }
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 {
                s += sep;
            }
            s.extend(l);
        }
        s
    }

    fn dirty(&self) -> bool {
        self.saved != Some(self.undo.len())
    }

    // ------------------------------------------------------------ Tampon

    fn end(&self) -> Pos {
        let y = self.lines.len() - 1;
        Pos { y, x: self.lines[y].len() }
    }

    fn slice(&self, a: Pos, b: Pos) -> String {
        if a.y == b.y {
            return self.lines[a.y][a.x..b.x].iter().collect();
        }
        let mut s: String = self.lines[a.y][a.x..].iter().collect();
        for l in &self.lines[a.y + 1..b.y] {
            s.push('\n');
            s.extend(l);
        }
        s.push('\n');
        s.extend(&self.lines[b.y][..b.x]);
        s
    }

    /// Seule fonction qui modifie le texte. Renvoie la fin du texte inséré.
    fn splice(&mut self, a: Pos, b: Pos, text: &str) -> Pos {
        self.blocks.truncate(a.y + 1);
        let tail = self.lines[b.y].split_off(b.x);
        self.lines.drain(a.y + 1..=b.y);
        self.lines[a.y].truncate(a.x);
        let mut parts = text.split('\n');
        self.lines[a.y].extend(parts.next().unwrap_or("").chars());
        let more: Vec<Vec<char>> = parts.map(|l| l.chars().collect()).collect();
        let y = a.y + more.len();
        self.lines.splice(a.y + 1..a.y + 1, more);
        let end = Pos { y, x: self.lines[y].len() };
        self.lines[y].extend(tail);
        end
    }

    /// Modification annulable, qui place le curseur à la fin.
    fn replace(&mut self, a: Pos, b: Pos, text: &str) {
        let removed = self.slice(a, b);
        if removed.is_empty() && text.is_empty() {
            return;
        }
        let before = self.cur;
        let after = self.splice(a, b, text);
        if self.saved.is_some_and(|s| s > self.undo.len()) {
            self.saved = None;
        }
        self.redo.clear();
        self.undo.push(Change { at: a, removed, inserted: text.into(), before, after, group: self.group });
        self.cur = after;
        self.anchor = None;
    }

    fn new_group(&mut self) {
        self.group += 1;
        self.typing = false;
    }

    fn step_history(&mut self, back: bool) {
        self.typing = false;
        self.anchor = None;
        let mut group = None;
        loop {
            let stack = if back { &mut self.undo } else { &mut self.redo };
            let Some(c) = stack.pop_if(|c| group.is_none_or(|g| g == c.group)) else { break };
            group = Some(c.group);
            let (old, new) = if back { (&c.inserted, &c.removed) } else { (&c.removed, &c.inserted) };
            let to = end_of(c.at, old);
            self.splice(c.at, to, new);
            self.cur = if back { c.before } else { c.after };
            if back { &mut self.redo } else { &mut self.undo }.push(c);
        }
        if group.is_none() {
            self.message = if back { "Rien à annuler" } else { "Rien à rétablir" }.into();
        }
    }

    // ------------------------------------------------------------ Sélection

    fn selection(&self) -> Option<(Pos, Pos)> {
        let a = self.anchor.filter(|&a| a != self.cur)?;
        Some((a.min(self.cur), a.max(self.cur)))
    }

    /// Sélection, ou ligne entière avec son retour à la ligne.
    fn selection_or_line(&self) -> (Pos, Pos) {
        self.selection().unwrap_or_else(|| {
            let y = self.cur.y;
            let end = if y + 1 < self.lines.len() { Pos { y: y + 1, x: 0 } } else { self.end() };
            (Pos { y, x: 0 }, end)
        })
    }

    /// Tape `text` à la place de la sélection.
    fn insert(&mut self, text: &str) {
        let (a, b) = self.selection().unwrap_or((self.cur, self.cur));
        self.replace(a, b, text);
    }

    fn copy(&mut self) {
        let (a, b) = self.selection_or_line();
        self.clip = self.slice(a, b);
        if self.system_clip && !term::clipboard_set(&self.clip) {
            self.message = "Copié dans l'éditeur seulement : presse-papiers occupé".into();
        }
    }

    fn clipboard(&self) -> String {
        let t = if self.system_clip { term::clipboard_get() } else { None };
        t.unwrap_or_else(|| self.clip.clone()).replace("\r\n", "\n").replace('\r', "\n")
    }

    // ------------------------------------------------------------ Déplacements

    fn left_of(&self, p: Pos) -> Pos {
        match p {
            Pos { y, x } if x > 0 => Pos { y, x: x - 1 },
            Pos { y, .. } if y > 0 => Pos { y: y - 1, x: self.lines[y - 1].len() },
            p => p,
        }
    }

    fn right_of(&self, p: Pos) -> Pos {
        if p.x < self.lines[p.y].len() {
            Pos { x: p.x + 1, ..p }
        } else if p.y + 1 < self.lines.len() {
            Pos { y: p.y + 1, x: 0 }
        } else {
            p
        }
    }

    fn word_left(&self, p: Pos) -> Pos {
        if p.x == 0 {
            return self.left_of(p);
        }
        let l = &self.lines[p.y];
        let mut x = p.x;
        while x > 0 && l[x - 1].is_whitespace() {
            x -= 1;
        }
        if x > 0 {
            let k = class(l[x - 1]);
            while x > 0 && class(l[x - 1]) == k {
                x -= 1;
            }
        }
        Pos { y: p.y, x }
    }

    fn word_right(&self, p: Pos) -> Pos {
        let l = &self.lines[p.y];
        if p.x == l.len() {
            return self.right_of(p);
        }
        let mut x = p.x;
        let k = class(l[x]);
        while x < l.len() && class(l[x]) == k {
            x += 1;
        }
        while x < l.len() && l[x].is_whitespace() {
            x += 1;
        }
        Pos { y: p.y, x }
    }

    fn column(&self, p: Pos) -> usize {
        self.lines[p.y][..p.x].iter().fold(0, |col, &c| col + cell_width(c, col))
    }

    fn vertical(&mut self, y: usize) -> Pos {
        let goal = *self.goal.get_or_insert(self.column(self.cur));
        let y = y.min(self.lines.len() - 1);
        let (mut x, mut col) = (0, 0);
        for &c in &self.lines[y] {
            col += cell_width(c, col);
            if col > goal {
                break;
            }
            x += 1;
        }
        Pos { y, x }
    }

    /// Destination si la touche est un déplacement.
    fn motion(&mut self, k: Key) -> Option<Pos> {
        let p = self.cur;
        if !matches!(k.code, Code::Up | Code::Down | Code::PageUp | Code::PageDown) {
            self.goal = None;
        }
        Some(match k.code {
            Code::Left if k.ctrl => self.word_left(p),
            Code::Right if k.ctrl => self.word_right(p),
            Code::Left => self.selection().filter(|_| !k.shift).map_or(self.left_of(p), |s| s.0),
            Code::Right => self.selection().filter(|_| !k.shift).map_or(self.right_of(p), |s| s.1),
            Code::Up if p.y == 0 => Pos::default(),
            Code::Down if p.y + 1 == self.lines.len() => self.end(),
            Code::Up => self.vertical(p.y - 1),
            Code::Down => self.vertical(p.y + 1),
            Code::PageUp => self.vertical(p.y.saturating_sub(self.page)),
            Code::PageDown => self.vertical(p.y + self.page),
            Code::Home if k.ctrl => Pos::default(),
            Code::End if k.ctrl => self.end(),
            Code::Home => {
                // D'abord le début du texte, puis la vraie colonne 0.
                let indent = self.lines[p.y].iter().take_while(|c| c.is_whitespace()).count();
                Pos { y: p.y, x: if p.x == indent { 0 } else { indent } }
            }
            Code::End => Pos { y: p.y, x: self.lines[p.y].len() },
            _ => return None,
        })
    }

    // ------------------------------------------------------------ Touches

    /// `pasting` : d'autres touches attendent déjà, c'est sans doute un collage.
    pub fn handle(&mut self, k: Key, pasting: bool) {
        self.message.clear();
        if self.prompt.is_some() {
            return self.handle_prompt(k);
        }
        if let Some(to) = self.motion(k) {
            self.typing = false;
            self.anchor = if k.shift { self.anchor.or(Some(self.cur)) } else { None };
            self.cur = to;
            return;
        }
        // Une suite de lettres s'annule d'un coup ; tout le reste séparément.
        let plain = matches!(k.code, Code::Char(c) if !k.ctrl && !c.is_whitespace());
        if !(plain && self.typing) {
            self.new_group();
        }
        self.typing = plain || matches!(k.code, Code::Char(' ')) && !k.ctrl;
        match (k.code, k.ctrl) {
            (Code::Char(c), false) => self.insert(c.encode_utf8(&mut [0; 4])),
            (Code::Enter, _) => {
                let start = self.selection().map_or(self.cur, |s| s.0);
                let line = &self.lines[start.y][..start.x];
                let indent: String = line.iter().take_while(|c| matches!(c, ' ' | '\t')).collect();
                self.insert(&if pasting { "\n".into() } else { format!("\n{indent}") });
            }
            (Code::Tab, _) => self.tab(k.shift),
            (Code::Backspace | Code::Delete, ctrl) => {
                let back = k.code == Code::Backspace;
                let (a, b) = self.selection().unwrap_or_else(|| {
                    let to = match (back, ctrl) {
                        (true, false) => self.left_of(self.cur),
                        (true, true) => self.word_left(self.cur),
                        (false, false) => self.right_of(self.cur),
                        (false, true) => self.word_right(self.cur),
                    };
                    (to.min(self.cur), to.max(self.cur))
                });
                self.replace(a, b, "");
            }
            (Code::Esc, _) => self.anchor = None,
            (Code::F(3), _) => self.find_next(!k.shift),
            (Code::Char('s'), _) => self.save(Then::Stay),
            (Code::Char('q'), _) => {
                if self.dirty() {
                    self.ask(Ask::SaveBeforeQuit, "");
                } else {
                    self.quit = true;
                }
            }
            (Code::Char('z'), _) if !k.shift => self.step_history(true),
            (Code::Char('z' | 'y'), _) => self.step_history(false),
            (Code::Char('a'), _) => {
                self.anchor = Some(Pos::default());
                self.cur = self.end();
            }
            (Code::Char('c'), _) => self.copy(),
            (Code::Char('x'), _) => {
                self.copy();
                let (a, b) = self.selection_or_line();
                self.replace(a, b, "");
            }
            (Code::Char('v'), _) => {
                let t = self.clipboard();
                self.insert(&t);
            }
            (Code::Char('k'), _) => self.delete_line(),
            (Code::Char('f'), _) => {
                let start = match self.selection() {
                    Some((a, b)) if a.y == b.y => self.slice(a, b),
                    _ => String::new(),
                };
                self.ask(Ask::Find { origin: self.cur }, &start);
            }
            (Code::Char('r'), _) => {
                let last = self.search.clone();
                self.ask(Ask::ReplaceWhat, &last);
            }
            (Code::Char('g'), _) => self.ask(Ask::Goto, ""),
            _ => {}
        }
    }

    fn delete_line(&mut self) {
        let y = self.cur.y;
        let (a, b) = if y + 1 < self.lines.len() {
            (Pos { y, x: 0 }, Pos { y: y + 1, x: 0 })
        } else if y > 0 {
            (self.left_of(Pos { y, x: 0 }), self.end())
        } else {
            (Pos::default(), self.end())
        };
        self.replace(a, b, "");
    }

    /// Indente la sélection de plusieurs lignes, ou insère une tabulation.
    fn tab(&mut self, unindent: bool) {
        let tabs = self.lines.iter().any(|l| l.first() == Some(&'\t'));
        let unit = if tabs { "\t".to_string() } else { " ".repeat(TAB) };
        let sel = self.selection();
        let many = sel.filter(|(a, b)| a.y != b.y);
        if many.is_none() && !unindent {
            let text = if tabs { unit } else { " ".repeat(TAB - self.column(sel.map_or(self.cur, |s| s.0)) % TAB) };
            return self.insert(&text);
        }
        let (a, b) = many.unwrap_or((self.cur, self.cur));
        // Une sélection qui s'arrête en colonne 0 ne touche pas cette ligne.
        let last = if b.y > a.y && b.x == 0 { b.y - 1 } else { b.y };
        let cur = self.cur;
        for y in a.y..=last {
            let start = Pos { y, x: 0 };
            if unindent {
                let l = &self.lines[y];
                let n = if l.first() == Some(&'\t') { 1 } else { l.iter().take(TAB).take_while(|&&c| c == ' ').count() };
                self.replace(start, Pos { y, x: n }, "");
            } else if !self.lines[y].is_empty() {
                self.replace(start, start, &unit);
            }
        }
        if many.is_some() {
            self.anchor = Some(Pos { y: a.y, x: 0 });
            self.cur = Pos { y: last, x: self.lines[last].len() };
        } else {
            self.cur = Pos { y: cur.y, x: cur.x.min(self.lines[cur.y].len()) };
        }
    }

    // ------------------------------------------------------------ Questions

    fn ask(&mut self, ask: Ask, start: &str) {
        self.typing = false;
        self.prompt = Some(Prompt { ask, input: start.chars().collect() });
    }

    fn handle_prompt(&mut self, k: Key) {
        let Some(mut p) = self.prompt.take() else { return };
        // Questions fermées : une seule touche suffit.
        if matches!(p.ask, Ask::SaveBeforeQuit | Ask::Overwrite(..)) {
            let yes = matches!(k.code, Code::Char('o' | 'O' | 'y' | 'Y')) && !k.ctrl;
            let no = matches!(k.code, Code::Char('n' | 'N')) && !k.ctrl;
            match p.ask {
                Ask::SaveBeforeQuit if yes => self.save(Then::Quit),
                Ask::SaveBeforeQuit if no => self.quit = true,
                Ask::Overwrite(path, then) if yes => self.write(path, then),
                _ if no || k.code == Code::Esc => self.message = "Annulé".into(),
                ask => self.prompt = Some(Prompt { ask, input: vec![] }),
            }
            return;
        }
        match (k.code, k.ctrl) {
            (Code::Esc, _) | (Code::Char('c' | 'q'), true) => {
                if let Ask::Find { origin } = p.ask {
                    self.cur = origin;
                    self.anchor = None;
                }
                self.message = "Annulé".into();
                return;
            }
            (Code::Enter, _) => return self.answer(p),
            (Code::Backspace, true) => p.input.clear(),
            (Code::Backspace, _) => drop(p.input.pop()),
            (Code::Char('v'), true) => {
                p.input.extend(self.clipboard().lines().next().unwrap_or("").chars());
            }
            (Code::Char(c), false) => p.input.push(c),
            _ => {}
        }
        // La recherche suit la frappe.
        if let Ask::Find { origin } = p.ask {
            self.cur = origin;
            self.anchor = None;
            let q: String = p.input.iter().collect();
            if !q.is_empty() && !self.find(&q, origin, true) {
                self.message = "introuvable".into();
            }
        }
        self.prompt = Some(p);
    }

    fn answer(&mut self, p: Prompt) {
        let text: String = p.input.iter().collect();
        if text.is_empty() && !matches!(p.ask, Ask::ReplaceWith { .. }) {
            self.message = "Annulé".into();
            return;
        }
        match p.ask {
            Ask::Find { origin } => {
                self.search = text.clone();
                self.message = if self.find(&text, origin, true) {
                    "F3 : suivant, Maj+F3 : précédent".into()
                } else {
                    format!("« {text} » introuvable")
                };
            }
            Ask::ReplaceWhat => self.ask(Ask::ReplaceWith { what: text }, ""),
            Ask::ReplaceWith { what } => self.replace_all(&what, &text),
            Ask::Goto => match text.trim().parse::<usize>() {
                Ok(n) => {
                    self.anchor = None;
                    self.cur = Pos { y: n.clamp(1, self.lines.len()) - 1, x: 0 };
                }
                Err(_) => self.message = "Numéro de ligne attendu".into(),
            },
            Ask::SaveAs(then) => match std::path::absolute(&text) {
                Ok(path) if path.exists() => self.ask(Ask::Overwrite(path, then), ""),
                Ok(path) => self.write(path, then),
                Err(e) => self.message = format!("{text} : {e}"),
            },
            Ask::SaveBeforeQuit | Ask::Overwrite(..) => {}
        }
    }

    // ------------------------------------------------------------ Recherche

    fn find_next(&mut self, forward: bool) {
        if self.search.is_empty() {
            return self.ask(Ask::Find { origin: self.cur }, "");
        }
        let q = self.search.clone();
        let from = match self.selection() {
            Some((a, b)) => if forward { b } else { a },
            None => self.cur,
        };
        if !self.find(&q, from, forward) {
            self.message = format!("« {q} » introuvable");
        }
    }

    /// Sélectionne l'occurrence la plus proche, en bouclant à la fin du fichier.
    fn find(&mut self, query: &str, from: Pos, forward: bool) -> bool {
        let q: Vec<char> = query.chars().collect();
        let n = self.lines.len();
        for step in 0..=n {
            let y = if forward { (from.y + step) % n } else { (from.y + n - step % n) % n };
            let all = matches_in(&self.lines[y], &q);
            let ok = |&x: &usize| match (step, forward) {
                (0, true) => x >= from.x,
                (0, false) => x < from.x,
                _ => true,
            };
            let hit = if forward { all.into_iter().find(ok) } else { all.into_iter().rev().find(ok) };
            if let Some(x) = hit {
                self.anchor = Some(Pos { y, x });
                self.cur = Pos { y, x: x + q.len() };
                return true;
            }
        }
        false
    }

    fn replace_all(&mut self, what: &str, with: &str) {
        self.search = what.into();
        let q: Vec<char> = what.chars().collect();
        let origin = self.cur;
        self.new_group();
        let mut count = 0;
        for y in 0..self.lines.len() {
            // De droite à gauche, pour que les positions restent justes.
            for x in matches_in(&self.lines[y], &q).into_iter().rev() {
                self.replace(Pos { y, x }, Pos { y, x: x + q.len() }, with);
                count += 1;
            }
        }
        self.anchor = None;
        self.cur = Pos { y: origin.y, x: origin.x.min(self.lines[origin.y].len()) };
        self.message = format!("{count} remplacement(s)");
    }

    // ------------------------------------------------------------ Enregistrement

    fn save(&mut self, then: Then) {
        match self.path.clone() {
            None => self.ask(Ask::SaveAs(then), ""),
            Some(p) if mtime(&p) != self.disk_time && p.exists() => self.ask(Ask::Overwrite(p, then), ""),
            Some(p) => self.write(p, then),
        }
    }

    fn write(&mut self, path: PathBuf, then: Then) {
        let text = self.contents();
        if let Err(e) = fs::write(&path, &text) {
            self.message = format!("Échec de l'enregistrement : {e}");
            return;
        }
        self.disk_time = mtime(&path);
        self.lang = highlight::detect(&path);
        self.blocks.truncate(1);
        self.message = format!("{} octets enregistrés", text.len());
        self.path = Some(path);
        self.saved = Some(self.undo.len());
        self.typing = false;
        self.quit = then == Then::Quit;
    }

    // ------------------------------------------------------------ Affichage

    fn scroll(&mut self, rows: usize, cols: usize) {
        self.page = rows.saturating_sub(1).max(1);
        self.top = self.top.min(self.cur.y).max((self.cur.y + 1).saturating_sub(rows));
        let col = self.column(self.cur);
        if col < self.left {
            self.left = col.saturating_sub(cols / 4);
        } else if col >= self.left + cols {
            self.left = col + 1 - cols + cols / 4;
        }
        // Ne pas garder un décalage devenu inutile.
        if col < cols && self.left > 0 && col < self.left + cols / 8 {
            self.left = 0;
        }
    }

    fn styles(&mut self, y: usize) -> Option<Vec<Style>> {
        let lang = self.lang?;
        while self.blocks.len() <= y {
            let i = self.blocks.len() - 1;
            self.blocks.push(highlight(lang, &self.lines[i], self.blocks[i]).1);
        }
        Some(highlight(lang, &self.lines[y], self.blocks[y]).0)
    }

    pub fn render(&mut self, width: usize, height: usize) -> String {
        let rows = height.saturating_sub(2).max(1);
        let digits = self.lines.len().to_string().len().max(3);
        // Sur un écran très étroit, on se passe des numéros.
        let gutter = if width > digits + 12 { digits + 2 } else { 0 };
        let cols = width.saturating_sub(gutter).max(1);
        self.scroll(rows, cols);

        let mut s = String::from("\x1b[?25l\x1b[H");
        for y in self.top..self.top + rows {
            if y < self.lines.len() {
                if gutter > 0 {
                    let color = if y == self.cur.y { "0" } else { "90" };
                    s += &format!("\x1b[{color}m{:>digits$}  \x1b[0m", y + 1);
                }
                self.render_line(&mut s, y, cols);
            } else {
                s += "\x1b[90m~\x1b[0m";
            }
            s += "\x1b[K\r\n";
        }

        let name = self.path.as_ref().map_or("[sans nom]".into(), |p| {
            p.file_name().map_or(p.display().to_string(), |n| n.to_string_lossy().into_owned())
        });
        let left = format!(" {name}{}", if self.dirty() { " (modifié)" } else { "" });
        let right = format!(
            "{}  {}  Ln {}/{}, Col {} ",
            self.lang.map_or("Texte", |l| l.name),
            if self.crlf { "CRLF" } else { "LF" },
            self.cur.y + 1,
            self.lines.len(),
            self.column(self.cur) + 1,
        );
        let gap = width.saturating_sub(str_width(&left) + str_width(&right));
        s += &format!("\x1b[7m{}\x1b[0m\r\n", fit(&format!("{left}{}{right}", " ".repeat(gap)), width));

        // Dernière ligne : on n'écrit jamais dans l'ultime case, l'écran défilerait.
        let room = width.saturating_sub(1);
        let mut at = (self.cur.y - self.top + 1, gutter + self.column(self.cur) - self.left + 1);
        let bottom = match &self.prompt {
            Some(p) => {
                let label = match &p.ask {
                    Ask::Find { .. } => "Chercher : ".into(),
                    Ask::ReplaceWhat => "Remplacer : ".into(),
                    Ask::ReplaceWith { what } => format!("Remplacer « {what} » par : "),
                    Ask::Goto => "Aller à la ligne : ".into(),
                    Ask::SaveAs(_) => "Enregistrer sous : ".into(),
                    Ask::Overwrite(p, _) if self.path.as_ref() == Some(p) => {
                        "Le fichier a changé sur le disque. L'écraser ? (o/n) ".into()
                    }
                    Ask::Overwrite(..) => "Ce fichier existe déjà. L'écraser ? (o/n) ".into(),
                    Ask::SaveBeforeQuit => "Enregistrer avant de quitter ? (o/n, Échap pour rester) ".to_string(),
                };
                let input: String = p.input.iter().collect();
                let line = label + &input;
                at = (rows + 2, str_width(&line).min(room) + 1);
                let note = if self.message.is_empty() { String::new() } else { format!("   [{}]", self.message) };
                line + &note
            }
            None => self.message.clone(),
        };
        s += &fit(&bottom, room);
        s += &format!("\x1b[K\x1b[{};{}H\x1b[?25h", at.0, at.1);
        s
    }

    fn render_line(&mut self, s: &mut String, y: usize, cols: usize) {
        let styles = self.styles(y);
        let sel = self.selection();
        let (from, to) = (self.left, self.left + cols);
        let mut col = 0;
        let mut last = (Style::Plain, false);
        for (x, &c) in self.lines[y].iter().enumerate() {
            let w = cell_width(c, col);
            let end = col + w;
            if end > to {
                break;
            }
            if col >= from || end > from {
                let p = Pos { y, x };
                let look = (styles.as_ref().map_or(Style::Plain, |v| v[x]), sel.is_some_and(|(a, b)| p >= a && p < b));
                if look != last {
                    *s += &format!("\x1b[0;{}{}m", look.0.ansi(), if look.1 { ";7" } else { "" });
                    last = look;
                }
                if c == '\t' || col < from {
                    *s += &" ".repeat(end - col.max(from));
                } else {
                    s.push(visible(c));
                }
            }
            col = end;
        }
        // Montre que le retour à la ligne fait partie de la sélection.
        let newline = Pos { y, x: self.lines[y].len() };
        if col >= from && col < to && sel.is_some_and(|(a, b)| newline >= a && newline < b) {
            *s += "\x1b[0;7m ";
        }
        *s += "\x1b[0m";
    }
}

fn class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

fn end_of(at: Pos, text: &str) -> Pos {
    match text.rsplit_once('\n') {
        Some((head, tail)) => Pos { y: at.y + head.matches('\n').count() + 1, x: tail.chars().count() },
        None => Pos { y: at.y, x: at.x + text.chars().count() },
    }
}

/// Débuts des occurrences, sans chevauchement. Sans majuscule dans la
/// recherche, la casse est ignorée.
fn matches_in(line: &[char], q: &[char]) -> Vec<usize> {
    let exact = q.iter().any(|c| c.is_uppercase());
    let same = |a: char, b: char| a == b || !exact && lower(a) == b;
    let (mut x, mut out) = (0, vec![]);
    while !q.is_empty() && x + q.len() <= line.len() {
        if line[x..x + q.len()].iter().zip(q).all(|(&a, &b)| same(a, b)) {
            out.push(x);
            x += q.len();
        } else {
            x += 1;
        }
    }
    out
}

/// Un caractère de contrôle ne doit jamais atteindre le terminal tel quel.
fn visible(c: char) -> char {
    if c.is_control() {
        '·'
    } else {
        c
    }
}

fn cell_width(c: char, col: usize) -> usize {
    if c == '\t' {
        TAB - col % TAB
    } else {
        char_width(visible(c))
    }
}

fn str_width(s: &str) -> usize {
    s.chars().map(|c| char_width(visible(c))).sum()
}

fn fit(s: &str, width: usize) -> String {
    let mut used = 0;
    s.chars()
        .map(visible)
        .take_while(|&c| {
            used += char_width(c);
            used <= width
        })
        .collect()
}

/// Écran secondaire : à la sortie, le terminal retrouve son contenu.
struct Screen(Terminal);

impl Screen {
    fn enter() -> io::Result<Screen> {
        let t = Terminal::raw()?;
        print!("\x1b[?1049h");
        Ok(Screen(t))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        print!("\x1b[?1049l\x1b[?25h");
        let _ = io::stdout().flush();
    }
}

pub fn run(path: Option<&Path>) -> io::Result<()> {
    let mut ed = Editor::open(path)?;
    let mut screen = Screen::enter()?;
    let mut pasting = false;
    while !ed.quit {
        if !pasting {
            let (w, h) = term::size();
            let frame = ed.render(w, h);
            let mut out = io::stdout().lock();
            out.write_all(frame.as_bytes())?;
            out.flush()?;
        }
        match screen.0.read()? {
            Event::Key(k) => {
                pasting = screen.0.has_pending_key();
                ed.handle(k, pasting);
            }
            Event::Resize => {
                print!("\x1b[2J");
                pasting = false;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(text: &str) -> Editor {
        let mut e = Editor::new();
        e.system_clip = false; // ne pas toucher au presse-papiers réel
        e.load(text);
        e
    }
    fn typ(e: &mut Editor, s: &str) {
        for c in s.chars() {
            key(e, if c == '\n' { Code::Enter } else { Code::Char(c) });
        }
    }
    fn key(e: &mut Editor, c: Code) {
        e.handle(Key::new(c), false);
    }
    fn shift(e: &mut Editor, c: Code) {
        e.handle(Key { shift: true, ..Key::new(c) }, false);
    }
    fn ctrl(e: &mut Editor, c: char) {
        e.handle(Key::ctrl(c), false);
    }

    #[test]
    fn aller_retour_identique() {
        for t in ["", "a", "a\n", "a\r\nb\r\n", "a\r\nb\nc", "\u{feff}é\n\n", "a\rb"] {
            assert_eq!(ed(t).contents(), t, "{t:?}");
        }
    }

    #[test]
    fn frappe_annuler_retablir() {
        let mut e = ed("");
        typ(&mut e, "été 😀\n  x\ny");
        let all = "été 😀\r\n  x\r\n  y";
        assert_eq!(e.contents(), all);
        assert!(e.dirty());
        let mut n = 0;
        while e.dirty() && n < 50 {
            ctrl(&mut e, 'z');
            n += 1;
        }
        assert_eq!(e.contents(), "");
        assert!(n < 10, "la frappe doit être groupée ({n})");
        for _ in 0..n {
            ctrl(&mut e, 'y');
        }
        assert_eq!(e.contents(), all);
    }

    #[test]
    fn collage_sans_indentation() {
        let mut e = ed("");
        typ(&mut e, "  a");
        e.handle(Key::new(Code::Enter), true);
        typ(&mut e, "b");
        assert_eq!(e.contents(), "  a\r\nb");
    }

    #[test]
    fn selection_couper_coller() {
        let mut e = ed("un\ndeux\ntrois");
        shift(&mut e, Code::Down);
        shift(&mut e, Code::Right);
        ctrl(&mut e, 'x');
        assert_eq!(e.contents(), "eux\ntrois");
        e.handle(Key { ctrl: true, ..Key::new(Code::End) }, false);
        ctrl(&mut e, 'v');
        assert_eq!(e.contents(), "eux\ntroisun\nd");
        ctrl(&mut e, 'a');
        typ(&mut e, "z");
        assert_eq!(e.contents(), "z");
    }

    #[test]
    fn effacement_aux_bords() {
        let mut e = ed("a\nb");
        key(&mut e, Code::Backspace);
        assert!(!e.dirty());
        key(&mut e, Code::End);
        key(&mut e, Code::Delete);
        assert_eq!(e.contents(), "ab");
        ctrl(&mut e, 'k');
        ctrl(&mut e, 'k');
        assert_eq!(e.contents(), "");
    }

    #[test]
    fn recherche_et_remplacement() {
        let mut e = ed("foo Foo\nbar foo");
        ctrl(&mut e, 'f');
        typ(&mut e, "foo\n");
        assert_eq!(e.selection(), Some((Pos { y: 0, x: 0 }, Pos { y: 0, x: 3 })));
        key(&mut e, Code::F(3));
        assert_eq!(e.cur, Pos { y: 0, x: 7 });
        key(&mut e, Code::F(3));
        assert_eq!(e.cur, Pos { y: 1, x: 7 });
        key(&mut e, Code::F(3));
        assert_eq!(e.cur, Pos { y: 0, x: 3 });
        shift(&mut e, Code::F(3));
        assert_eq!(e.cur, Pos { y: 1, x: 7 });
        ctrl(&mut e, 'r');
        typ(&mut e, "\nfoofoo\n");
        assert_eq!(e.contents(), "foofoo foofoo\nbar foofoo");
        ctrl(&mut e, 'z');
        assert_eq!(e.contents(), "foo Foo\nbar foo");
        assert!(!e.dirty());
    }

    #[test]
    fn indentation_de_bloc() {
        let mut e = ed("a\n\nb\nc");
        for _ in 0..3 {
            shift(&mut e, Code::Down);
        }
        key(&mut e, Code::Tab);
        assert_eq!(e.contents(), "    a\n\n    b\nc");
        shift(&mut e, Code::Tab);
        assert_eq!(e.contents(), "a\n\nb\nc");
        ctrl(&mut e, 'z');
        ctrl(&mut e, 'z');
        assert_eq!(e.contents(), "a\n\nb\nc");
        assert!(!e.dirty());
    }

    #[test]
    fn enregistrement_et_conflit() {
        let dir = std::env::temp_dir().join(format!("red-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.rs");
        let mut e = Editor::open(Some(&p)).unwrap();
        e.system_clip = false;
        typ(&mut e, "x");
        ctrl(&mut e, 's');
        assert!(!e.dirty());
        assert_eq!(fs::read_to_string(&p).unwrap(), "x");
        // Modifié ailleurs entre-temps : il faut demander.
        fs::write(&p, "ailleurs").unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        fs::File::options().write(true).open(&p).unwrap().set_modified(later).unwrap();
        typ(&mut e, "y");
        ctrl(&mut e, 's');
        assert_eq!(fs::read_to_string(&p).unwrap(), "ailleurs");
        typ(&mut e, "o");
        assert_eq!(fs::read_to_string(&p).unwrap(), "xy");
        // Quitter avec des changements : question, puis enregistrement.
        typ(&mut e, "z");
        ctrl(&mut e, 'q');
        assert!(!e.quit);
        typ(&mut e, "o");
        assert!(e.quit);
        assert_eq!(fs::read_to_string(&p).unwrap(), "xyz");
        fs::write(&p, [0xE9, 0x20]).unwrap();
        assert!(Editor::open(Some(&p)).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn annuler_au_dela_de_l_enregistrement() {
        let mut e = ed("a");
        typ(&mut e, "b");
        e.saved = Some(e.undo.len());
        ctrl(&mut e, 'z');
        assert!(e.dirty());
        typ(&mut e, "c");
        assert!(e.dirty(), "même profondeur, mais texte différent");
    }

    #[test]
    fn affichage() {
        let mut e = ed("\tx\x1b[31m\n漢字");
        e.lang = highlight::detect(Path::new("a.rs"));
        let f = e.render(40, 6);
        assert!(f.contains("    x·["), "{f:?}");
        assert_eq!(f.matches("\r\n").count(), 5);
        // Tailles extrêmes et curseur loin à droite : pas de panique.
        e.cur = e.end();
        for (w, h) in [(1, 1), (2, 2), (5, 3), (16, 4), (200, 50)] {
            e.render(w, h);
        }
        let mut e = ed(&"漢\t".repeat(300));
        for x in 0..600 {
            e.cur.x = x;
            e.render(23, 5);
        }
    }

    /// Des milliers de touches au hasard : invariants et annulation complète.
    #[test]
    fn touches_aleatoires() {
        let start = "fn a() {\n\tb();\n}\n\nétoile 漢字";
        let codes = [
            Code::Char('a'), Code::Char(' '), Code::Char('é'), Code::Enter, Code::Tab, Code::Backspace,
            Code::Delete, Code::Up, Code::Down, Code::Left, Code::Right, Code::Home, Code::End,
            Code::PageUp, Code::PageDown, Code::Esc, Code::F(3),
        ];
        let ctrls = ['z', 'y', 'c', 'x', 'v', 'a', 'k', 'f', 'r', 'g'];
        let mut seed = 42u64;
        let mut rnd = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..20 {
            let mut e = ed(start);
            for _ in 0..500 {
                let mut k = if rnd(4) == 0 { Key::ctrl(ctrls[rnd(ctrls.len())]) } else { Key::new(codes[rnd(codes.len())]) };
                k.shift = rnd(3) == 0;
                k.ctrl |= rnd(8) == 0 && !matches!(k.code, Code::Char(_));
                e.handle(k, false);
                assert!(e.cur.y < e.lines.len() && e.cur.x <= e.lines[e.cur.y].len());
                if e.contents().len() > 20_000 {
                    break;
                }
                e.render(30, 8);
            }
            e.prompt = None;
            while !e.undo.is_empty() {
                ctrl(&mut e, 'z');
            }
            assert_eq!(e.contents(), start);
        }
    }
}
