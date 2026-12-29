//! Commandes internes.

use crate::editor;
use crate::line::columns;
use crate::shell::{home, which, Input, Output, Shell, Sink};
use crate::term::{self, decode, CodePage};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub type Builtin = fn(&mut Shell, &[String], &mut Input, &mut Sink, &mut Output) -> i32;
/// Une commande simple renvoie son code, ou une erreur que l'on affiche.
type Res = Result<i32, String>;
type Simple = fn(&mut Shell, &[String], &mut Input, &mut Sink) -> Res;

macro_rules! builtins {
    ($($name:literal $func:ident $help:literal,)*) => {
        const HELP: &[(&str, &str)] = &[$(($name, $help)),*];
        pub fn find(name: &str) -> Option<Builtin> {
            match name {
                $($name => Some(|sh, a, i, o, e| report($name, $func, sh, a, i, o, e)),)*
                _ => None,
            }
        }
    };
}

builtins! {
    "alias" alias "alias [nom=valeur]    définit ou affiche les alias",
    "cat" cat "cat [fichier…]        affiche des fichiers ou l'entrée",
    "cd" cd "cd [dossier | -]      change de dossier",
    "clear" clear "clear                 efface l'écran",
    "cp" cp "cp [-r] src… dest     copie",
    "echo" echo "echo [-n] texte…      affiche du texte",
    "edit" edit "edit [fichier]        ouvre l'éditeur de texte",
    "env" env_cmd "env                   liste les variables d'environnement",
    "exit" exit "exit [code]           quitte",
    "export" export "export NOM[=valeur]   transmet une variable aux programmes",
    "false" false_cmd "false                 échoue",
    "fg" fg "fg [n]                attend une tâche de fond",
    "help" help "help                  affiche cette aide",
    "history" history "history [n]           affiche l'historique",
    "jobs" jobs "jobs                  liste les tâches de fond",
    "kill" kill "kill n                arrête une tâche de fond",
    "ls" ls "ls [-la] [chemin…]    liste un dossier",
    "mkdir" mkdir "mkdir dossier…        crée des dossiers (et leurs parents)",
    "mv" mv "mv src… dest          déplace ou renomme",
    "pwd" pwd "pwd                   affiche le dossier courant",
    "rm" rm "rm [-rf] chemin…      supprime définitivement",
    "source" source "source fichier        exécute un script dans ce shell",
    "touch" touch "touch fichier…        crée un fichier ou met à jour sa date",
    "true" true_cmd "true                  réussit",
    "type" type_cmd "type nom…             dit ce qu'est une commande",
    "unalias" unalias "unalias nom…          supprime un alias",
    "unset" unset "unset nom…            supprime une variable",
}

pub fn names() -> impl Iterator<Item = &'static str> {
    HELP.iter().map(|(n, _)| *n)
}

fn report(n: &str, f: Simple, sh: &mut Shell, a: &[String], i: &mut Input, o: &mut Sink, e: &mut Output) -> i32 {
    f(sh, a, i, o).unwrap_or_else(|m| {
        let _ = writeln!(e, "{n}: {m}");
        1
    })
}

fn text(e: io::Error) -> String {
    e.to_string()
}

fn at(path: impl AsRef<Path>) -> impl Fn(io::Error) -> String {
    let p = path.as_ref().display().to_string();
    move |e| format!("{p} : {e}")
}

/// Sépare les options à une lettre des autres arguments. `--` met fin aux options.
fn options<'a>(args: &'a [String], allowed: &str) -> Result<(String, Vec<&'a str>), String> {
    let (mut flags, mut rest, mut done) = (String::new(), Vec::new(), false);
    for a in args {
        match a.strip_prefix('-') {
            Some("-") if !done => done = true,
            Some(f) if !done && !f.is_empty() => {
                if let Some(c) = f.chars().find(|&c| !allowed.contains(c)) {
                    return Err(format!("option inconnue : -{c}"));
                }
                flags += f;
            }
            _ => rest.push(a.as_str()),
        }
    }
    Ok((flags, rest))
}

/// Applique `f` à chaque argument sans s'arrêter à la première erreur.
fn each(args: &[&str], mut f: impl FnMut(&str) -> Result<(), String>) -> Res {
    if args.is_empty() {
        return Err("argument manquant".into());
    }
    let errors: Vec<String> = args.iter().filter_map(|a| f(a).err()).collect();
    if errors.is_empty() {
        Ok(0)
    } else {
        Err(errors.join("\n    "))
    }
}

fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

// ---------------------------------------------------------------- Shell

fn cd(sh: &mut Shell, args: &[String], _: &mut Input, out: &mut Sink) -> Res {
    let target = match args {
        [] => home().ok_or("dossier personnel inconnu")?,
        [a] if a == "-" => sh.previous_dir.clone().ok_or("pas de dossier précédent")?,
        // « D: » seul désigne la racine du lecteur.
        [a] if a.len() == 2 && a.ends_with(':') => PathBuf::from(format!("{a}\\")),
        [a] => PathBuf::from(a),
        _ => return Err("un seul dossier attendu".into()),
    };
    let old = env::current_dir().ok();
    env::set_current_dir(&target).map_err(at(&target))?;
    sh.previous_dir = old;
    if args.first().is_some_and(|a| a == "-") {
        return pwd(sh, &[], &mut Input::Null, out);
    }
    Ok(0)
}

fn pwd(_: &mut Shell, _: &[String], _: &mut Input, out: &mut Sink) -> Res {
    writeln!(out, "{}", env::current_dir().map_err(text)?.display()).map_err(text)?;
    Ok(0)
}

fn echo(_: &mut Shell, args: &[String], _: &mut Input, out: &mut Sink) -> Res {
    let (newline, args) = match args {
        [n, rest @ ..] if n == "-n" => ("", rest),
        _ => ("\n", args),
    };
    write!(out, "{}{newline}", args.join(" ")).map_err(text)?;
    Ok(0)
}

fn exit(sh: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    let code = match args {
        [] => sh.status,
        [n] => n.parse().map_err(|_| format!("{n} : nombre attendu"))?,
        _ => return Err("un seul code attendu".into()),
    };
    sh.exit = Some(code);
    Ok(code)
}

fn true_cmd(_: &mut Shell, _: &[String], _: &mut Input, _: &mut Sink) -> Res {
    Ok(0)
}

fn false_cmd(_: &mut Shell, _: &[String], _: &mut Input, _: &mut Sink) -> Res {
    Ok(1)
}

fn clear(_: &mut Shell, _: &[String], _: &mut Input, out: &mut Sink) -> Res {
    if out.is_terminal() {
        write!(out, "\x1b[H\x1b[2J\x1b[3J").map_err(text)?;
    }
    Ok(0)
}

fn help(_: &mut Shell, _: &[String], _: &mut Input, out: &mut Sink) -> Res {
    let mut s = String::from("Commandes internes :\n");
    for (_, h) in HELP {
        s += &format!("  {h}\n");
    }
    s += "
Syntaxe :
  a | b    a && b    a || b    a ; b    a &    # commentaire
  < f    > f    >> f    2> f    2>&1
  $VAR  ${VAR}  $?  $(commande)  ~  *  ?
  'texte brut'  \"texte avec $VAR\"  (« \\ » est un caractère ordinaire)

Touches :
  Tab complète    Haut/Bas historique    Ctrl+W/U/K efface    Ctrl+L écran    Ctrl+D quitte

Démarrage : ~/.rshrc    Commandes de cmd.exe : cmd /c dir
";
    out.write_all(s.as_bytes()).map_err(text)?;
    Ok(0)
}

fn alias(sh: &mut Shell, args: &[String], _: &mut Input, out: &mut Sink) -> Res {
    if args.is_empty() {
        let mut all: Vec<_> = sh.aliases.iter().collect();
        all.sort();
        for (n, v) in all {
            writeln!(out, "alias {n}='{v}'").map_err(text)?;
        }
        return Ok(0);
    }
    each(&strs(args), |a| match a.split_once('=') {
        Some((n, v)) if !n.is_empty() => {
            sh.aliases.insert(n.into(), v.into());
            Ok(())
        }
        Some(_) => Err("nom d'alias vide".into()),
        None => match sh.aliases.get(a) {
            Some(v) => writeln!(out, "alias {a}='{v}'").map_err(text),
            None => Err(format!("{a} : alias inconnu")),
        },
    })
}

fn unalias(sh: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    each(&strs(args), |a| sh.aliases.remove(a).map(drop).ok_or(format!("{a} : alias inconnu")))
}

fn env_cmd(_: &mut Shell, _: &[String], _: &mut Input, out: &mut Sink) -> Res {
    for (k, v) in env::vars_os() {
        writeln!(out, "{}={}", k.to_string_lossy(), v.to_string_lossy()).map_err(text)?;
    }
    Ok(0)
}

fn export(sh: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    each(&strs(args), |a| {
        let (name, value) = match a.split_once('=') {
            Some((n, v)) => (n, v.to_string()),
            None => (a, sh.get_var(a).unwrap_or_default()),
        };
        if !crate::parser::is_name(name) {
            return Err(format!("{name} : nom de variable invalide"));
        }
        sh.vars.remove(name);
        env::set_var(name, value.replace('\0', ""));
        Ok(())
    })
}

fn unset(sh: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    each(&strs(args), |a| {
        if !crate::parser::is_name(a) {
            return Err(format!("{a} : nom de variable invalide"));
        }
        sh.vars.remove(a);
        env::remove_var(a);
        Ok(())
    })
}

fn type_cmd(sh: &mut Shell, args: &[String], _: &mut Input, out: &mut Sink) -> Res {
    each(&strs(args), |a| {
        let what = if let Some(v) = sh.aliases.get(a) {
            format!("alias de « {v} »")
        } else if find(a).is_some() {
            "commande interne".into()
        } else if let Some(p) = which(a) {
            p.display().to_string()
        } else {
            return Err(format!("{a} : introuvable"));
        };
        writeln!(out, "{a} : {what}").map_err(text)
    })
}

fn source(sh: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    let [file] = args else { return Err("un fichier attendu".into()) };
    Ok(sh.source(Path::new(file)))
}

fn history(sh: &mut Shell, args: &[String], _: &mut Input, out: &mut Sink) -> Res {
    let all = &sh.history.entries;
    let n = match args {
        [] => all.len(),
        [n, ..] => n.parse().map_err(|_| format!("{n} : nombre attendu"))?,
    };
    for (i, l) in all.iter().enumerate().skip(all.len().saturating_sub(n)) {
        writeln!(out, "{:5}  {l}", i + 1).map_err(text)?;
    }
    Ok(0)
}

fn jobs(sh: &mut Shell, _: &[String], _: &mut Input, out: &mut Sink) -> Res {
    for j in &mut sh.jobs {
        let state = j.poll().map_or("en cours".into(), |c| format!("terminé ({c})"));
        writeln!(out, "[{}] {state}  {}", j.id, j.text).map_err(text)?;
    }
    Ok(0)
}

fn job_index(sh: &Shell, args: &[String]) -> Result<usize, String> {
    let id = match args {
        [] => return sh.jobs.len().checked_sub(1).ok_or("aucune tâche".into()),
        [n, ..] => n.trim_start_matches('%'),
    };
    sh.jobs.iter().position(|j| j.id.to_string() == id).ok_or(format!("{id} : tâche inconnue"))
}

fn fg(sh: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    let i = job_index(sh, args)?;
    let job = sh.jobs.remove(i);
    Ok(sh.wait_job(job))
}

fn kill(sh: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    if args.is_empty() {
        return Err("numéro de tâche attendu (voir « jobs »)".into());
    }
    let i = job_index(sh, args)?;
    for c in &mut sh.jobs[i].children {
        c.kill().map_err(text)?;
    }
    Ok(0)
}

fn edit(_: &mut Shell, args: &[String], _: &mut Input, out: &mut Sink) -> Res {
    if args.len() > 1 {
        return Err("un seul fichier à la fois".into());
    }
    if !out.is_terminal() || !io::stdin().is_terminal() {
        return Err("il faut un terminal".into());
    }
    editor::run(args.first().map(Path::new)).map_err(text)?;
    Ok(0)
}

// ---------------------------------------------------------------- Fichiers

fn cat(_: &mut Shell, args: &[String], input: &mut Input, out: &mut Sink) -> Res {
    if args.is_empty() {
        copy_out(input, out).map_err(text)?;
        return Ok(0);
    }
    each(&strs(args), |a| {
        if a == "-" {
            return copy_out(input, out).map_err(text);
        }
        if Path::new(a).is_dir() {
            return Err(format!("{a} : est un dossier"));
        }
        let mut f = fs::File::open(a).map_err(at(a))?;
        copy_out(&mut f, out).map_err(at(a))
    })
}

fn copy_out(from: &mut impl io::Read, out: &mut Sink) -> io::Result<()> {
    if !out.is_terminal() {
        return io::copy(from, out).map(drop);
    }
    // La console n'accepte que de l'UTF-8 : on convertit ligne par ligne.
    let mut r = BufReader::new(from);
    let mut line = Vec::new();
    while r.read_until(b'\n', &mut line)? > 0 && !term::interrupted() {
        out.write_all(decode(&line, CodePage::Ansi).as_bytes())?;
        line.clear();
    }
    Ok(())
}

fn ls(_: &mut Shell, args: &[String], _: &mut Input, out: &mut Sink) -> Res {
    let (flags, mut paths) = options(args, "la")?;
    if paths.is_empty() {
        paths.push(".");
    }
    let (long, all) = (flags.contains('l'), flags.contains('a'));
    let several = paths.len() > 1;
    each(&paths, |p| {
        let path = Path::new(p);
        // Nom affiché et chemin réel de chaque entrée.
        let mut items: Vec<(String, PathBuf)> = Vec::new();
        if path.is_dir() {
            if several {
                writeln!(out, "{p} :").map_err(text)?;
            }
            for e in fs::read_dir(path).map_err(at(p))? {
                let e = e.map_err(at(p))?;
                items.push((e.file_name().to_string_lossy().into_owned(), e.path()));
            }
            const HIDDEN: u32 = 0x2;
            items.retain(|(n, p)| {
                all || !(n.starts_with('.')
                    || p.symlink_metadata().is_ok_and(|m| m.file_attributes() & HIDDEN != 0))
            });
            items.sort_by_key(|(n, _)| n.to_lowercase());
        } else {
            path.symlink_metadata().map_err(at(p))?;
            items.push((p.into(), path.into()));
        }
        let color = out.is_terminal();
        let mut names = Vec::new();
        for (name, real) in items {
            let meta = real.symlink_metadata().ok();
            let (dir, link) = (real.is_dir(), meta.as_ref().is_some_and(|m| m.is_symlink()));
            let exe = real.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
            let code = if link { "36" } else if dir { "1;34" } else if exe { "32" } else { "" };
            let name = if dir { name + "/" } else { name };
            let shown = if color && !code.is_empty() { format!("\x1b[{code}m{name}\x1b[0m") } else { name };
            if long {
                let kind = if link { 'l' } else if dir { 'd' } else { '-' };
                let size = meta.as_ref().filter(|_| !dir).map_or("-".into(), |m| m.len().to_string());
                let date = meta.map_or(String::new(), |m| term::format_filetime(m.last_write_time()));
                writeln!(out, "{kind} {size:>12}  {date:16}  {shown}").map_err(text)?;
            } else if color {
                names.push(shown);
            } else {
                writeln!(out, "{shown}").map_err(text)?;
            }
        }
        write!(out, "{}", columns(&names, term::size().0)).map_err(text)
    })
}

fn mkdir(_: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    let (_, dirs) = options(args, "p")?;
    each(&dirs, |d| fs::create_dir_all(d).map_err(at(d)))
}

fn touch(_: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    each(&strs(args), |f| {
        let file = fs::OpenOptions::new().create(true).append(true).open(f).map_err(at(f))?;
        drop(file);
        let file = fs::OpenOptions::new().write(true).open(f).map_err(at(f))?;
        file.set_modified(std::time::SystemTime::now()).map_err(at(f))
    })
}

fn rm(_: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    let (flags, paths) = options(args, "rf")?;
    let force = flags.contains('f');
    if paths.is_empty() && force {
        return Ok(0);
    }
    each(&paths, |p| {
        let path = Path::new(p);
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if force && e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(at(p)(e)),
        };
        const DIRECTORY: u32 = 0x10;
        if meta.is_symlink() {
            // On retire le lien, jamais ce qu'il désigne.
            let is_dir = meta.file_attributes() & DIRECTORY != 0;
            return if is_dir { fs::remove_dir(path) } else { fs::remove_file(path) }.map_err(at(p));
        }
        if !meta.is_dir() {
            return fs::remove_file(path).map_err(at(p));
        }
        if !flags.contains('r') {
            return Err(format!("{p} : est un dossier (ajoutez -r)"));
        }
        // Garde-fou : ni le dossier courant, ni un parent, ni une racine, ni ~.
        let full = path.canonicalize().map_err(at(p))?;
        let holds = |d: Option<PathBuf>| {
            d.and_then(|d| d.canonicalize().ok()).is_some_and(|d| d.starts_with(&full))
        };
        if full.parent().is_none() || holds(env::current_dir().ok()) || holds(home()) {
            return Err(format!("{p} : refus de supprimer ce dossier"));
        }
        fs::remove_dir_all(path).map_err(at(p))
    })
}

/// Destination réelle : si `dest` est un dossier, on garde le nom de la source.
fn transfer(
    args: &[&str],
    f: impl Fn(&Path, &Path) -> Result<(), String>,
) -> Res {
    let Some((dest, sources)) = args.split_last().filter(|(_, s)| !s.is_empty()) else {
        return Err("il faut une source et une destination".into());
    };
    let dest = Path::new(dest);
    if sources.len() > 1 && !dest.is_dir() {
        return Err(format!("{} : n'est pas un dossier", dest.display()));
    }
    each(sources, |s| {
        let src = Path::new(s);
        let target = match src.file_name() {
            Some(n) if dest.is_dir() => dest.join(n),
            _ => dest.to_path_buf(),
        };
        f(src, &target)
    })
}

fn cp(_: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    let (flags, rest) = options(args, "r")?;
    transfer(&rest, |src, dest| {
        let real = src.canonicalize().map_err(at(src))?;
        if dest.canonicalize().is_ok_and(|d| d == real) {
            return Err(format!("{} : source et destination identiques", src.display()));
        }
        if !real.is_dir() {
            return fs::copy(src, dest).map(drop).map_err(at(src));
        }
        if !flags.contains('r') {
            return Err(format!("{} : est un dossier (ajoutez -r)", src.display()));
        }
        fs::create_dir_all(dest).map_err(at(dest))?;
        if dest.canonicalize().map_err(at(dest))?.starts_with(&real) {
            let _ = fs::remove_dir(dest); // seulement s'il vient d'être créé, donc vide
            return Err(format!("{} : copie d'un dossier dans lui-même", src.display()));
        }
        copy_tree(src, dest)
    })
}

fn copy_tree(src: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(at(dest))?;
    for e in fs::read_dir(src).map_err(at(src))? {
        let e = e.map_err(at(src))?;
        let (from, to) = (e.path(), dest.join(e.file_name()));
        let kind = e.file_type().map_err(at(&from))?;
        if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else if kind.is_symlink() && from.is_dir() {
            return Err(format!("{} : lien vers un dossier, non copié", from.display()));
        } else {
            fs::copy(&from, &to).map_err(at(&from))?;
        }
    }
    Ok(())
}

fn mv(_: &mut Shell, args: &[String], _: &mut Input, _: &mut Sink) -> Res {
    let (_, rest) = options(args, "")?;
    transfer(&rest, |src, dest| fs::rename(src, dest).map_err(at(src)))
}
