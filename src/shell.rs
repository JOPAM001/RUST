//! Exécution : expansion des mots, redirections, pipelines, tâches de fond.

use crate::builtins;
use crate::complete;
use crate::line::{History, LineEditor, ReadLine};
use crate::parser::{self, Command, Link, ParseError, Pipeline, Redir, RedirKind, Seg, Word};
use crate::term::{self, CodePage, Modes};
use std::collections::HashMap;
use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, PipeReader, PipeWriter, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;

/// D'où une commande lit.
pub enum Input {
    Inherit,
    Null,
    File(File),
    Pipe(PipeReader),
}

impl Input {
    fn into_stdio(self) -> Stdio {
        match self {
            Input::Inherit => Stdio::inherit(),
            Input::Null => Stdio::null(),
            Input::File(f) => f.into(),
            Input::Pipe(p) => p.into(),
        }
    }
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Input::Inherit => io::stdin().read(buf),
            Input::Null => Ok(0),
            Input::File(f) => f.read(buf),
            Input::Pipe(p) => p.read(buf),
        }
    }
}

/// Où une commande écrit.
pub enum Output {
    Stdout,
    Stderr,
    File(File),
    Pipe(PipeWriter),
}

impl Output {
    fn try_clone(&self) -> io::Result<Output> {
        Ok(match self {
            Output::Stdout => Output::Stdout,
            Output::Stderr => Output::Stderr,
            Output::File(f) => Output::File(f.try_clone()?),
            Output::Pipe(p) => Output::Pipe(p.try_clone()?),
        })
    }

    fn into_stdio(self) -> Stdio {
        match self {
            Output::Stdout => io::stdout().into(),
            Output::Stderr => io::stderr().into(),
            Output::File(f) => f.into(),
            Output::Pipe(p) => p.into(),
        }
    }

    pub fn is_terminal(&self) -> bool {
        match self {
            Output::Stdout => io::stdout().is_terminal(),
            Output::Stderr => io::stderr().is_terminal(),
            _ => false,
        }
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Output::Stdout => io::stdout().write(buf),
            Output::Stderr => io::stderr().write(buf),
            Output::File(f) => f.write(buf),
            Output::Pipe(p) => p.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Output::Stdout => io::stdout().flush(),
            Output::Stderr => io::stderr().flush(),
            _ => Ok(()),
        }
    }
}

pub struct Job {
    pub id: usize,
    pub text: String,
    pub children: Vec<Child>,
}

impl Job {
    /// Code de sortie si tout est terminé.
    pub fn poll(&mut self) -> Option<i32> {
        let mut last = Some(0);
        for c in &mut self.children {
            last = match c.try_wait() {
                Ok(Some(s)) => Some(exit_code(s)),
                Ok(None) => return None,
                Err(_) => Some(1),
            };
        }
        last
    }
}

#[derive(Default)]
pub struct Shell {
    /// Variables propres au shell ; celles exportées sont dans l'environnement.
    pub vars: HashMap<String, String>,
    pub aliases: HashMap<String, String>,
    pub args: Vec<String>,
    pub status: i32,
    pub jobs: Vec<Job>,
    pub history: History,
    pub exit: Option<i32>,
    pub previous_dir: Option<PathBuf>,
    source_depth: usize,
}

pub fn home() -> Option<PathBuf> {
    env::var_os("USERPROFILE").filter(|h| !h.is_empty()).map(PathBuf::from)
}

impl Shell {
    pub fn new(args: Vec<String>) -> Shell {
        Shell { args, ..Shell::default() }
    }

    // ------------------------------------------------------------ Boucles

    pub fn interactive(&mut self) -> io::Result<i32> {
        let original = Modes::save()?;
        let modes = original.with_ansi();
        modes.restore();
        term::survive_ctrl_c();
        if let Some(h) = home() {
            self.history = History::load(h.join(".rsh_history"));
            let rc = h.join(".rshrc");
            if rc.is_file() {
                self.source(&rc);
            }
        }
        println!("rsh {} — « help » pour l'aide, « exit » pour quitter", env!("CARGO_PKG_VERSION"));

        let mut pending = String::new();
        while self.exit.is_none() {
            self.report_finished_jobs();
            term::clear_interrupted();
            let prompt = if pending.is_empty() { self.prompt() } else { "\x1b[2m… \x1b[0m".into() };
            let shell = &*self;
            let completer = |line: &[char], cursor: usize| complete::complete(shell, line, cursor);
            match LineEditor::new(&prompt, &self.history, &completer).read()? {
                ReadLine::Eof if pending.is_empty() => self.exit = Some(self.status),
                ReadLine::Eof | ReadLine::Cancelled => pending.clear(),
                ReadLine::Line(l) => {
                    self.history.add(&l);
                    pending.push_str(&l);
                    self.feed(&mut pending, "rsh");
                    modes.restore();
                }
            }
        }
        original.restore();
        Ok(self.exit.unwrap_or(0))
    }

    /// Exécute `pending` si la commande est complète ; sinon attend la suite.
    fn feed(&mut self, pending: &mut String, origin: &str) {
        match parser::parse(pending, &self.aliases) {
            Err(ParseError::Incomplete(_)) => {
                pending.push('\n');
                return;
            }
            Err(ParseError::Syntax(m)) => {
                eprintln!("{origin}: erreur de syntaxe : {m}");
                self.status = 2;
            }
            Ok(steps) => self.run_steps(steps, &Output::Stdout),
        }
        pending.clear();
    }

    /// Exécute un script ligne à ligne.
    pub fn run_script(&mut self, text: &str, origin: &str) -> i32 {
        let mut pending = String::new();
        let mut line_no = 0;
        for line in text.trim_start_matches('\u{feff}').lines() {
            line_no += 1;
            pending.push_str(line);
            self.feed(&mut pending, &format!("{origin}:{line_no}"));
            if self.exit.is_some() || term::interrupted() {
                break;
            }
        }
        if self.exit.is_none() && !pending.is_empty() {
            if let Err(ParseError::Incomplete(m)) = parser::parse(&pending, &self.aliases) {
                eprintln!("{origin}:{line_no}: fin inattendue : {m}");
                self.status = 2;
            }
        }
        self.exit.unwrap_or(self.status)
    }

    pub fn source(&mut self, path: &Path) -> i32 {
        if self.source_depth >= 50 {
            eprintln!("rsh: source : trop de fichiers imbriqués");
            return 1;
        }
        match std::fs::read(path) {
            Ok(b) => {
                self.source_depth += 1;
                let code = self.run_script(&term::decode(&b, CodePage::Ansi), &path.display().to_string());
                self.source_depth -= 1;
                code
            }
            Err(e) => {
                eprintln!("rsh: {} : {e}", path.display());
                127
            }
        }
    }

    fn prompt(&self) -> String {
        let cwd = env::current_dir().unwrap_or_default();
        let shown = match home().and_then(|h| cwd.strip_prefix(h).map(Path::to_path_buf).ok()) {
            Some(p) if p.as_os_str().is_empty() => "~".into(),
            Some(p) => format!("~\\{}", p.display()),
            None => cwd.display().to_string(),
        };
        let status = if self.status == 0 { String::new() } else { format!("\x1b[31m[{}] ", self.status) };
        format!("{status}\x1b[1;36m{shown}\x1b[0m \x1b[32m>\x1b[0m ")
    }

    fn report_finished_jobs(&mut self) {
        self.jobs.retain_mut(|j| match j.poll() {
            Some(code) => {
                println!("[{}] terminé ({code})  {}", j.id, j.text);
                false
            }
            None => true,
        });
    }

    // ------------------------------------------------------------ Variables

    pub fn get_var(&self, name: &str) -> Option<String> {
        match name {
            "?" => Some(self.status.to_string()),
            "$" => Some(std::process::id().to_string()),
            "#" => Some(self.args.len().saturating_sub(1).to_string()),
            "@" => Some(self.args.get(1..).unwrap_or_default().join(" ")),
            n if n.starts_with(|c: char| c.is_ascii_digit()) => self.args.get(n.parse::<usize>().ok()?).cloned(),
            n => self
                .vars
                .get(n)
                .cloned()
                .or_else(|| env::var_os(n).map(|v| v.to_string_lossy().into_owned())),
        }
    }

    pub fn set_var(&mut self, name: &str, value: String) {
        // L'environnement refuse les caractères nuls.
        let value = value.replace('\0', "");
        if env::var_os(name).is_some() {
            env::set_var(name, value);
        } else {
            self.vars.insert(name.into(), value);
        }
    }

    // ------------------------------------------------------------ Expansion

    fn substitute(&mut self, source: &str) -> io::Result<String> {
        let steps = match parser::parse(source, &self.aliases) {
            Ok(s) => s,
            Err(ParseError::Incomplete(m)) => return Err(io::Error::other(m)),
            Err(ParseError::Syntax(m)) => return Err(io::Error::other(m)),
        };
        let (mut reader, writer) = io::pipe()?;
        // Lecture en parallèle, sinon une longue sortie remplirait le tube.
        let collect = thread::spawn(move || {
            let mut b = Vec::new();
            reader.read_to_end(&mut b).map(|_| b)
        });
        let out = Output::Pipe(writer);
        // Comme dans un sous-shell, « exit » ne quitte que la substitution.
        let exit = self.exit.take();
        self.run_steps(steps, &out);
        self.exit = exit;
        drop(out);
        let bytes = collect.join().map_err(|_| io::Error::other("lecture interrompue"))??;
        let text = term::decode(&bytes, CodePage::Oem);
        Ok(text.trim_end_matches(['\n', '\r']).to_string())
    }

    /// Un mot donne zéro, un ou plusieurs arguments.
    fn expand(&mut self, word: &Word) -> io::Result<Vec<String>> {
        // Chaque caractère se souvient s'il était protégé : les jokers protégés sont inertes.
        type Field = Vec<(char, bool)>;
        let mut fields: Vec<Field> = Vec::new();
        let mut cur: Option<Field> = None;
        let quoted_chars = |s: &str| s.chars().map(|c| (c, true)).collect::<Vec<_>>();

        for (i, seg) in word.iter().enumerate() {
            match seg {
                Seg::Lit { text, quoted: true } => cur.get_or_insert_default().extend(quoted_chars(text)),
                Seg::Lit { text, quoted: false } => {
                    let mut text = text.as_str();
                    let f = cur.get_or_insert_default();
                    if i == 0 {
                        if let Some(rest) = text.strip_prefix('~') {
                            let alone = rest.is_empty() && word.len() == 1;
                            if alone || rest.starts_with(['/', '\\']) {
                                if let Some(h) = home() {
                                    f.extend(quoted_chars(&h.to_string_lossy()));
                                    text = rest;
                                }
                            }
                        }
                    }
                    f.extend(text.chars().map(|c| (c, false)));
                }
                Seg::Var { name, .. } if name == "@" => {
                    for (n, a) in self.args.iter().skip(1).enumerate() {
                        if n > 0 {
                            fields.extend(cur.take());
                        }
                        cur.get_or_insert_default().extend(quoted_chars(a));
                    }
                }
                // Une variable n'est jamais redécoupée : les chemins ont souvent des espaces.
                Seg::Var { name, quoted } => {
                    let v = self.get_var(name).unwrap_or_default();
                    if *quoted || !v.is_empty() {
                        cur.get_or_insert_default().extend(quoted_chars(&v));
                    }
                }
                Seg::Sub { source, quoted } => {
                    let v = self.substitute(source)?;
                    if *quoted {
                        cur.get_or_insert_default().extend(quoted_chars(&v));
                    } else {
                        for c in v.chars() {
                            if c.is_whitespace() {
                                fields.extend(cur.take());
                            } else {
                                cur.get_or_insert_default().push((c, true));
                            }
                        }
                    }
                }
            }
        }
        fields.extend(cur);

        let mut out = Vec::new();
        for f in fields {
            let plain = || f.iter().map(|(c, _)| c).collect::<String>();
            if f.iter().any(|&(c, q)| !q && (c == '*' || c == '?')) {
                let found = glob(&f);
                if found.is_empty() {
                    out.push(plain());
                }
                out.extend(found);
            } else {
                out.push(plain());
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------ Exécution

    fn run_steps(&mut self, steps: Vec<parser::Step>, out: &Output) {
        for s in steps {
            let run = match s.link {
                Link::Always => true,
                Link::And => self.status == 0,
                Link::Or => self.status != 0,
            };
            if run {
                self.status = self.run_pipeline(s.pipeline, out, s.background);
            }
            if self.exit.is_some() || term::interrupted() {
                break;
            }
        }
    }

    fn run_pipeline(&mut self, cmds: Pipeline, out: &Output, background: bool) -> i32 {
        let count = cmds.len();
        let mut children = Vec::new();
        let mut names = Vec::new();
        let mut input = if background { Input::Null } else { Input::Inherit };
        let mut status = 0;
        let mut last_is_child = false;

        for (i, cmd) in cmds.into_iter().enumerate() {
            let last = i + 1 == count;
            let stage_input = std::mem::replace(&mut input, Input::Null);
            let result = (|| {
                let stdout = if last {
                    out.try_clone()?
                } else {
                    let (r, w) = io::pipe()?;
                    input = Input::Pipe(r);
                    Output::Pipe(w)
                };
                self.run_command(cmd, stage_input, stdout, last, background, &mut names)
            })();
            last_is_child = false;
            match result {
                Ok(Outcome::Child(c)) => {
                    children.push(c);
                    last_is_child = true;
                }
                Ok(Outcome::Done(code)) => status = code,
                Err(e) => {
                    eprintln!("rsh: {e}");
                    status = if e.kind() == io::ErrorKind::NotFound { 127 } else { 1 };
                }
            }
        }

        if background {
            if children.is_empty() {
                return status;
            }
            let id = self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
            println!("[{id}] {}", children.last().map_or(0, Child::id));
            self.jobs.push(Job { id, text: names.join(" | "), children });
            return 0;
        }
        for mut c in children {
            let code = c.wait().map_or(1, exit_code);
            if last_is_child {
                status = code;
            }
        }
        status
    }

    fn run_command(
        &mut self,
        cmd: Command,
        mut stdin: Input,
        mut stdout: Output,
        last: bool,
        background: bool,
        names: &mut Vec<String>,
    ) -> io::Result<Outcome> {
        let mut argv = Vec::new();
        let before = self.status;
        for w in &cmd.words {
            argv.extend(self.expand(w)?);
        }
        let mut assigns = Vec::new();
        for (name, w) in &cmd.assigns {
            assigns.push((name.clone(), self.expand(w)?.join(" ")));
        }
        // `A=$(cmd)` garde le code de cmd ; une simple affectation donne 0.
        let has_sub = cmd.assigns.iter().any(|(_, w)| w.iter().any(|s| matches!(s, Seg::Sub { .. })));
        let assign_status = if has_sub { self.status } else { 0 };
        self.status = before;

        let mut stderr = Output::Stderr;
        for r in &cmd.redirs {
            match r {
                Redir::Dup { from: 2, to: 1 } => stderr = stdout.try_clone()?,
                Redir::Dup { from: 1, to: 2 } => stdout = stderr.try_clone()?,
                Redir::Dup { .. } => {}
                Redir::File { kind, target } => {
                    let names = self.expand(target)?;
                    let [name] = names.as_slice() else {
                        return Err(io::Error::other("la redirection doit désigner un seul fichier"));
                    };
                    let path = if name == "/dev/null" { "NUL" } else { name };
                    let explain = |e: io::Error| io::Error::other(format!("{name} : {e}"));
                    match kind {
                        RedirKind::In => stdin = Input::File(File::open(path).map_err(explain)?),
                        RedirKind::Out { fd, append } => {
                            let mut o = OpenOptions::new();
                            o.create(true);
                            if *append {
                                o.append(true);
                            } else {
                                o.write(true).truncate(true);
                            }
                            let f = Output::File(o.open(path).map_err(explain)?);
                            if *fd == 2 {
                                stderr = f;
                            } else {
                                stdout = f;
                            }
                        }
                    }
                }
            }
        }

        let Some(name) = argv.first().cloned() else {
            for (n, v) in assigns {
                self.set_var(&n, v);
            }
            return Ok(Outcome::Done(assign_status));
        };
        names.push(argv.join(" "));

        if let Some(builtin) = builtins::find(&name) {
            if background {
                return Err(io::Error::other(format!("{name} : commande interne, impossible en arrière-plan")));
            }
            // Au milieu d'un pipeline, personne ne lit encore : on écrit depuis un fil.
            if !last {
                let mut buf = Vec::new();
                let code = builtin(self, &argv[1..], &mut stdin, &mut Sink::Buffer(&mut buf), &mut stderr);
                thread::spawn(move || {
                    let _ = stdout.write_all(&buf);
                });
                return Ok(Outcome::Done(code));
            }
            let code = builtin(self, &argv[1..], &mut stdin, &mut Sink::Direct(&mut stdout), &mut stderr);
            let _ = stdout.flush();
            return Ok(Outcome::Done(code));
        }

        let path = which(&name).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("{name} : commande introuvable"))
        })?;
        let _ = io::stdout().flush();
        let mut c = std::process::Command::new(path);
        c.args(&argv[1..])
            .envs(assigns)
            .stdin(stdin.into_stdio())
            .stdout(stdout.into_stdio())
            .stderr(stderr.into_stdio());
        if background {
            // Hors du groupe du shell : Ctrl+C ne touche pas les tâches de fond.
            c.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        let child = c.spawn().map_err(|e| io::Error::other(format!("{name} : {e}")))?;
        Ok(Outcome::Child(child))
    }

    /// Attend une tâche de fond ; Ctrl+C l'arrête.
    pub fn wait_job(&mut self, mut job: Job) -> i32 {
        loop {
            if let Some(code) = job.poll() {
                return code;
            }
            if term::interrupted() {
                for c in &mut job.children {
                    let _ = c.kill();
                }
                return 130;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }
}

fn exit_code(s: ExitStatus) -> i32 {
    const CONTROL_C_EXIT: i32 = 0xC000013Au32 as i32;
    match s.code() {
        Some(CONTROL_C_EXIT) => 130, // convention des shells Unix
        c => c.unwrap_or(1),
    }
}

enum Outcome {
    Child(Child),
    Done(i32),
}

/// Sortie standard vue par une commande interne.
pub enum Sink<'a> {
    Direct(&'a mut Output),
    Buffer(&'a mut Vec<u8>),
}

impl Sink<'_> {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Sink::Direct(o) if o.is_terminal())
    }
}

impl Write for Sink<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Sink::Direct(o) => o.write(b),
            Sink::Buffer(v) => v.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Sink::Direct(o) => o.flush(),
            Sink::Buffer(_) => Ok(()),
        }
    }
}

// ---------------------------------------------------------------- Recherche

pub fn path_extensions() -> Vec<String> {
    env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Trouve l'exécutable d'une commande. Le dossier courant n'est pas fouillé :
/// il faut écrire `./prog`.
pub fn which(name: &str) -> Option<PathBuf> {
    // symlink_metadata : les alias du Microsoft Store ne sont pas de vrais fichiers.
    let exists = |p: &Path| p.symlink_metadata().is_ok_and(|m| !m.is_dir());
    let exts = path_extensions();
    let has_ext = exts.iter().any(|e| name.to_lowercase().ends_with(e.as_str()));
    let try_base = |base: &Path| {
        if has_ext && exists(base) {
            return Some(base.to_path_buf());
        }
        exts.iter()
            .map(|e| {
                let mut p = base.as_os_str().to_owned();
                p.push(e);
                PathBuf::from(p)
            })
            .find(|p| exists(p))
    };
    if name.contains(['/', '\\', ':']) {
        return try_base(&std::path::absolute(name).ok()?);
    }
    env::split_paths(&env::var_os("PATH")?).filter(|d| d.is_absolute()).find_map(|d| try_base(&d.join(name)))
}

/// Développe `*` et `?`, dossier par dossier, sans tenir compte de la casse.
fn glob(pattern: &[(char, bool)]) -> Vec<String> {
    let mut results = vec![String::new()];
    let mut rest = pattern;
    while !rest.is_empty() {
        let is_sep = |c: char| c == '/' || c == '\\';
        let end = rest.iter().position(|p| is_sep(p.0)).unwrap_or(rest.len());
        let sep_end = end + rest[end..].iter().take_while(|p| is_sep(p.0)).count();
        let (part, sep) = (&rest[..end], &rest[end..sep_end]);
        rest = &rest[sep_end..];
        let sep: String = sep.iter().map(|p| p.0).collect();

        let wild = part.iter().any(|&(c, q)| !q && (c == '*' || c == '?'));
        let mut next = Vec::new();
        for base in results {
            if !wild {
                let text: String = part.iter().map(|p| p.0).collect();
                next.push(format!("{base}{text}{sep}"));
                continue;
            }
            let dir = if base.is_empty() { "." } else { &base };
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            let mut names: Vec<String> = entries
                .flatten()
                .filter(|e| sep.is_empty() || e.path().is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.') || part[0].0 == '.')
                .filter(|n| wildcard(part, &n.chars().collect::<Vec<_>>()))
                .collect();
            names.sort_by_key(|n| n.to_lowercase());
            next.extend(names.into_iter().map(|n| format!("{base}{n}{sep}")));
        }
        results = next;
    }
    results.retain(|p| Path::new(p).symlink_metadata().is_ok());
    results
}

fn wildcard(p: &[(char, bool)], s: &[char]) -> bool {
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while j < s.len() {
        match p.get(i) {
            Some(('*', false)) => {
                star = Some((i, j));
                i += 1;
            }
            Some(&(c, q)) if (c == '?' && !q) || c.to_lowercase().eq(s[j].to_lowercase()) => {
                i += 1;
                j += 1;
            }
            _ => match star {
                // On revient à la dernière étoile, qui absorbe un caractère de plus.
                Some((si, sj)) => {
                    star = Some((si, sj + 1));
                    i = si + 1;
                    j = sj + 1;
                }
                None => return false,
            },
        }
    }
    p[i..].iter().all(|&(c, q)| c == '*' && !q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jokers() {
        let m = |p: &str, s: &str| {
            wildcard(&p.chars().map(|c| (c, false)).collect::<Vec<_>>(), &s.chars().collect::<Vec<_>>())
        };
        assert!(m("*.rs", "Main.RS"));
        assert!(m("a*b*c", "aXbbYc"));
        assert!(m("?é*", "né"));
        assert!(!m("*.rs", "main.rst"));
        assert!(!m("?", ""));
    }
}
