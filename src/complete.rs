//! Complétion avec Tab : commandes, puis fichiers.

use crate::builtins;
use crate::shell::{home, path_extensions, Shell};
use std::collections::BTreeSet;
use std::{env, fs};

#[derive(Default, Debug)]
pub struct Completion {
    /// Début du mot à remplacer (jusqu'au curseur).
    pub start: usize,
    /// Nouveau texte, s'il fait avancer la saisie.
    pub replacement: Option<String>,
    /// Sinon, les possibilités à afficher.
    pub choices: Vec<String>,
}

/// Début du mot sous le curseur, son contenu sans guillemets,
/// et s'il est en position de commande.
fn current_word(line: &[char]) -> (usize, String, bool) {
    let (mut start, mut text, mut quote) = (0, String::new(), None);
    let mut command = true;
    for (i, &c) in line.iter().enumerate() {
        match quote {
            Some(q) if q == c => quote = None,
            Some(_) => text.push(c),
            None => match c {
                '"' | '\'' => quote = Some(c),
                '|' | '&' | ';' | '(' => {
                    (start, command) = (i + 1, true);
                    text.clear();
                }
                '<' | '>' => {
                    (start, command) = (i + 1, false);
                    text.clear();
                }
                c if c.is_whitespace() => {
                    command &= text.is_empty();
                    start = i + 1;
                    text.clear();
                }
                c => text.push(c),
            },
        }
    }
    (start, text, command)
}

/// Ajoute des guillemets si nécessaire. On peut continuer à taper après le
/// guillemet fermant : `"mon dossier\"fichier` reste un seul mot.
fn quote(path: &str) -> String {
    let special = |c: char| c.is_whitespace() || "|&;<>()'\"$*?#".contains(c);
    if !path.contains(special) {
        return path.into();
    }
    let q = if path.contains('$') && !path.contains('\'') { '\'' } else { '"' };
    // Le tilde doit rester hors des guillemets pour être développé.
    let (head, tail) = match path.get(..2) {
        Some("~\\" | "~/") => path.split_at(2),
        _ => ("", path),
    };
    format!("{head}{q}{tail}{q}")
}

pub fn complete(shell: &Shell, line: &[char], cursor: usize) -> Completion {
    let (start, word, command) = current_word(&line[..cursor]);
    let is_path = word.contains(['/', '\\']);
    let lower = word.to_lowercase();
    let mut found = BTreeSet::new();
    if command && !is_path {
        if !word.is_empty() {
            commands(shell, &mut found);
            found.retain(|n: &String| n.to_lowercase().starts_with(&lower));
        }
    } else {
        found.extend(files(&word));
    }

    let found: Vec<String> = found.into_iter().collect();
    let mut result = Completion { start, ..Completion::default() };
    match found.as_slice() {
        [] => {}
        [one] => {
            let dir = one.ends_with(['\\', '/']);
            result.replacement = Some(quote(one) + if dir { "" } else { " " });
        }
        many => {
            let common = common_prefix(many);
            if common.chars().count() > word.chars().count() {
                result.replacement = Some(quote(&common));
            } else {
                let name = |p: &String| {
                    let end = p.trim_end_matches(['\\', '/']);
                    p[end.rfind(['\\', '/']).map_or(0, |i| i + 1)..].to_string()
                };
                result.choices = many.iter().map(name).collect();
            }
        }
    }
    result
}

fn common_prefix(items: &[String]) -> String {
    let mut common: Vec<char> = items[0].chars().collect();
    for i in &items[1..] {
        let same = common.iter().zip(i.chars()).take_while(|(a, b)| a.to_lowercase().eq(b.to_lowercase())).count();
        common.truncate(same);
    }
    common.into_iter().collect()
}

fn commands(shell: &Shell, out: &mut BTreeSet<String>) {
    out.extend(builtins::names().map(String::from));
    out.extend(shell.aliases.keys().cloned());
    let exts = path_extensions();
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(name) = e.file_name().into_string() else { continue };
            let lower = name.to_lowercase();
            if let Some(x) = exts.iter().find(|x| lower.ends_with(x.as_str())) {
                out.extend(name.get(..name.len() - x.len()).map(str::to_lowercase));
            }
        }
    }
}

fn files(word: &str) -> Vec<String> {
    let split = word.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let (dir, prefix) = word.split_at(split);
    let real = match (dir.strip_prefix('~'), home()) {
        (Some(rest), Some(h)) => format!("{}{rest}", h.display()),
        _ if dir.is_empty() => ".".into(),
        _ => dir.into(),
    };
    let lower = prefix.to_lowercase();
    let sep = if dir.ends_with('/') { '/' } else { '\\' };
    fs::read_dir(real)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let hidden = name.starts_with('.') && !prefix.starts_with('.');
            if hidden || !name.to_lowercase().starts_with(&lower) {
                return None;
            }
            let end = if e.path().is_dir() { sep.to_string() } else { String::new() };
            Some(format!("{dir}{name}{end}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(s: &str) -> (usize, String, bool) {
        current_word(&s.chars().collect::<Vec<_>>())
    }

    #[test]
    fn mot_courant() {
        assert_eq!(word("ec"), (0, "ec".into(), true));
        assert_eq!(word("cat \"mon fi"), (4, "mon fi".into(), false));
        assert_eq!(word("cd \"a b\\\"fi"), (3, "a b\\fi".into(), false));
        assert_eq!(word("a | gr"), (4, "gr".into(), true));
        assert_eq!(word("a > "), (4, "".into(), false));
    }

    #[test]
    fn guillemets() {
        assert_eq!(quote("a.txt"), "a.txt");
        assert_eq!(quote("mon doc"), "\"mon doc\"");
        assert_eq!(quote("~\\mon doc\\"), "~\\\"mon doc\\\"");
    }

    #[test]
    fn commande_interne() {
        let l: Vec<char> = "unali".chars().collect();
        assert_eq!(complete(&Shell::default(), &l, 5).replacement.as_deref(), Some("unalias "));
    }
}
