//! Analyse d'une ligne de commande : texte -> jetons -> arbre.
//!
//! La barre oblique inverse n'est pas un caractère d'échappement, puisqu'elle
//! sépare les dossiers sous Windows. On protège les caractères avec des guillemets.

use std::collections::HashMap;
use std::iter::Peekable;

#[derive(Clone, Debug, PartialEq)]
pub enum Seg {
    Lit { text: String, quoted: bool },
    Var { name: String, quoted: bool },
    Sub { source: String, quoted: bool },
}

pub type Word = Vec<Seg>;

#[derive(Clone, Debug, PartialEq)]
pub enum RedirKind {
    In,
    Out { fd: u8, append: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Redir {
    File { kind: RedirKind, target: Word },
    /// `2>&1` : `from` va là où va `to`.
    Dup { from: u8, to: u8 },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Command {
    pub assigns: Vec<(String, Word)>,
    pub words: Vec<Word>,
    pub redirs: Vec<Redir>,
}

pub type Pipeline = Vec<Command>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Link {
    Always,
    And,
    Or,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub link: Link,
    pub pipeline: Pipeline,
    pub background: bool,
}

#[derive(Debug, PartialEq)]
pub enum ParseError {
    /// Il manque la suite (guillemet ouvert, `|` en fin de ligne…).
    Incomplete(&'static str),
    Syntax(String),
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(Word),
    Pipe,
    And,
    Or,
    Semi,
    Amp,
    Newline,
    Redir(RedirKind),
    Dup(u8, u8),
}

type Chars<'a> = Peekable<std::str::Chars<'a>>;

pub fn is_name(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && c.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn push_lit(word: &mut Word, c: char) {
    if let Some(Seg::Lit { text, quoted: false }) = word.last_mut() {
        text.push(c);
    } else {
        word.push(Seg::Lit { text: c.into(), quoted: false });
    }
}

fn lex(src: &str) -> Result<Vec<Token>, ParseError> {
    let mut it = src.chars().peekable();
    let mut out = Vec::new();
    let mut word: Word = Vec::new();

    fn flush(word: &mut Word, out: &mut Vec<Token>) {
        if !word.is_empty() {
            out.push(Token::Word(std::mem::take(word)));
        }
    }

    while let Some(c) = it.next() {
        let mut double = |next: char| it.next_if_eq(&next).is_some();
        match c {
            '\n' => {
                flush(&mut word, &mut out);
                out.push(Token::Newline);
            }
            c if c.is_whitespace() => flush(&mut word, &mut out),
            '#' if word.is_empty() => while it.next_if(|&c| c != '\n').is_some() {},
            '|' => {
                let t = if double('|') { Token::Or } else { Token::Pipe };
                flush(&mut word, &mut out);
                out.push(t);
            }
            '&' => {
                let t = if double('&') { Token::And } else { Token::Amp };
                flush(&mut word, &mut out);
                out.push(t);
            }
            ';' => {
                flush(&mut word, &mut out);
                out.push(Token::Semi);
            }
            '<' => {
                flush(&mut word, &mut out);
                out.push(Token::Redir(RedirKind::In));
            }
            '>' => {
                // Un « 2 » collé au chevron est un descripteur, pas un argument.
                let fd = match word.as_slice() {
                    [Seg::Lit { text, quoted: false }] if text == "1" => Some(1),
                    [Seg::Lit { text, quoted: false }] if text == "2" => Some(2),
                    _ => None,
                };
                match fd {
                    Some(_) => word.clear(),
                    None => flush(&mut word, &mut out),
                }
                let fd = fd.unwrap_or(1);
                if double('&') {
                    match it.next() {
                        Some('1') => out.push(Token::Dup(fd, 1)),
                        Some('2') => out.push(Token::Dup(fd, 2)),
                        _ => return Err(ParseError::Syntax("après « >& » il faut 1 ou 2".into())),
                    }
                } else {
                    let append = double('>');
                    out.push(Token::Redir(RedirKind::Out { fd, append }));
                }
            }
            '\'' => {
                let mut text = String::new();
                loop {
                    match it.next() {
                        Some('\'') => break,
                        Some(c) => text.push(c),
                        None => return Err(ParseError::Incomplete("apostrophe non fermée")),
                    }
                }
                word.push(Seg::Lit { text, quoted: true });
            }
            '"' => lex_double(&mut it, &mut word)?,
            '$' => match lex_dollar(&mut it, false)? {
                Some(seg) => word.push(seg),
                None => push_lit(&mut word, '$'),
            },
            c => push_lit(&mut word, c),
        }
    }
    flush(&mut word, &mut out);
    Ok(out)
}

fn lex_double(it: &mut Chars, word: &mut Word) -> Result<(), ParseError> {
    let mut text = String::new();
    let start = word.len();
    loop {
        match it.next() {
            None => return Err(ParseError::Incomplete("guillemet non fermé")),
            Some('"') => break,
            Some('$') => match lex_dollar(it, true)? {
                Some(seg) => {
                    if !text.is_empty() {
                        word.push(Seg::Lit { text: std::mem::take(&mut text), quoted: true });
                    }
                    word.push(seg);
                }
                None => text.push('$'),
            },
            Some(c) => text.push(c),
        }
    }
    // `""` compte comme un argument vide.
    if !text.is_empty() || word.len() == start {
        word.push(Seg::Lit { text, quoted: true });
    }
    Ok(())
}

/// Appelée juste après un `$`. `None` : c'était un dollar ordinaire.
fn lex_dollar(it: &mut Chars, quoted: bool) -> Result<Option<Seg>, ParseError> {
    let name = match it.peek().copied() {
        Some(c @ ('?' | '$' | '#' | '@' | '0'..='9')) => {
            it.next();
            c.to_string()
        }
        Some('{') => {
            it.next();
            let mut name = String::new();
            loop {
                match it.next() {
                    Some('}') => break,
                    Some(c) => name.push(c),
                    None => return Err(ParseError::Incomplete("accolade non fermée")),
                }
            }
            let special = name.parse::<usize>().is_ok() || matches!(name.as_str(), "?" | "$" | "#" | "@");
            if !special && !is_name(&name) {
                return Err(ParseError::Syntax(format!("« ${{{name}}} » : nom de variable invalide")));
            }
            name
        }
        Some('(') => {
            it.next();
            return Ok(Some(Seg::Sub { source: lex_substitution(it)?, quoted }));
        }
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            let mut name = String::new();
            while let Some(c) = it.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
                name.push(c);
            }
            name
        }
        _ => return Ok(None),
    };
    Ok(Some(Seg::Var { name, quoted }))
}

/// Texte brut jusqu'à la parenthèse fermante, en sautant celles entre guillemets.
fn lex_substitution(it: &mut Chars) -> Result<String, ParseError> {
    let mut source = String::new();
    let mut depth = 1;
    let mut quote = None;
    for c in it {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Ok(source);
                }
            }
            _ => {}
        }
        source.push(c);
    }
    Err(ParseError::Incomplete("parenthèse non fermée"))
}

/// Remplace les alias en position de commande.
fn expand_aliases(tokens: Vec<Token>, aliases: &HashMap<String, String>) -> Result<Vec<Token>, ParseError> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut at_command = true;
    let mut after_redir = false;
    for t in tokens {
        match &t {
            Token::Word(_) if after_redir => after_redir = false,
            Token::Word(w) if at_command => {
                if split_assign(w).is_none() {
                    at_command = false;
                    let mut seen: Vec<String> = Vec::new();
                    let mut head = vec![t];
                    // Un alias peut en appeler un autre, mais pas lui-même.
                    while let Some(Token::Word(w)) = head.first() {
                        let [Seg::Lit { text, quoted: false }] = w.as_slice() else { break };
                        let Some(value) = aliases.get(text).filter(|_| !seen.contains(text)) else { break };
                        seen.push(text.clone());
                        head.splice(..1, lex(value)?);
                    }
                    out.extend(head);
                    continue;
                }
            }
            Token::Word(_) | Token::Dup(..) => {}
            Token::Redir(_) => after_redir = true,
            _ => at_command = true,
        }
        out.push(t);
    }
    Ok(out)
}

/// `NOM=valeur` -> (NOM, valeur)
fn split_assign(w: &Word) -> Option<(String, Word)> {
    let Some(Seg::Lit { text, quoted: false }) = w.first() else { return None };
    let (name, rest) = text.split_once('=')?;
    if !is_name(name) {
        return None;
    }
    let mut value = Vec::new();
    if !rest.is_empty() {
        value.push(Seg::Lit { text: rest.into(), quoted: false });
    }
    value.extend_from_slice(&w[1..]);
    Some((name.into(), value))
}

pub fn parse(src: &str, aliases: &HashMap<String, String>) -> Result<Vec<Step>, ParseError> {
    let mut it = expand_aliases(lex(src)?, aliases)?.into_iter().peekable();
    let mut steps: Vec<Step> = Vec::new();
    let mut link = Link::Always;
    loop {
        while it.next_if_eq(&Token::Newline).is_some() {}
        if it.peek().is_none() {
            if link != Link::Always {
                return Err(ParseError::Incomplete("commande attendue après « && » ou « || »"));
            }
            return Ok(steps);
        }
        let pipeline = parse_pipeline(&mut it)?;
        let end = it.next();
        let background = end == Some(Token::Amp);
        if background && link != Link::Always {
            return Err(ParseError::Syntax("« & » ne s'applique qu'à un pipeline seul, sans « && » ni « || »".into()));
        }
        steps.push(Step { link, pipeline, background });
        link = match end {
            Some(Token::And) => Link::And,
            Some(Token::Or) => Link::Or,
            _ => Link::Always,
        };
    }
}

fn parse_pipeline(it: &mut Peekable<std::vec::IntoIter<Token>>) -> Result<Pipeline, ParseError> {
    let mut cmds = vec![parse_command(it)?];
    while it.next_if_eq(&Token::Pipe).is_some() {
        while it.next_if_eq(&Token::Newline).is_some() {}
        if it.peek().is_none() {
            return Err(ParseError::Incomplete("commande attendue après « | »"));
        }
        cmds.push(parse_command(it)?);
    }
    Ok(cmds)
}

fn parse_command(it: &mut Peekable<std::vec::IntoIter<Token>>) -> Result<Command, ParseError> {
    let mut cmd = Command::default();
    loop {
        match it.next_if(|t| matches!(t, Token::Word(_) | Token::Redir(_) | Token::Dup(..))) {
            Some(Token::Word(w)) => match split_assign(&w) {
                Some(a) if cmd.words.is_empty() => cmd.assigns.push(a),
                _ => cmd.words.push(w),
            },
            Some(Token::Redir(kind)) => match it.next() {
                Some(Token::Word(target)) => cmd.redirs.push(Redir::File { kind, target }),
                _ => return Err(ParseError::Syntax("nom de fichier attendu après la redirection".into())),
            },
            Some(Token::Dup(from, to)) => cmd.redirs.push(Redir::Dup { from, to }),
            _ => break,
        }
    }
    if cmd == Command::default() {
        let what = match it.peek() {
            Some(Token::Pipe) => "|",
            Some(Token::And) => "&&",
            Some(Token::Or) => "||",
            Some(Token::Semi) => ";",
            Some(Token::Amp) => "&",
            _ => "fin de ligne",
        };
        return Err(ParseError::Syntax(format!("commande attendue avant « {what} »")));
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Vec<Step>, ParseError> {
        parse(s, &HashMap::new())
    }
    fn lit(s: &str) -> Word {
        vec![Seg::Lit { text: s.into(), quoted: false }]
    }

    #[test]
    fn enchainements() {
        let s = p("a | b && c || d; e &").unwrap();
        assert_eq!(s.iter().map(|s| s.link).collect::<Vec<_>>(), [Link::Always, Link::And, Link::Or, Link::Always]);
        assert_eq!(s[0].pipeline.len(), 2);
        assert!(s[3].background);
    }

    #[test]
    fn antislash_litteral() {
        assert_eq!(p(r"cd C:\Users\x").unwrap()[0].pipeline[0].words[1], lit(r"C:\Users\x"));
    }

    #[test]
    fn redirections() {
        let s = p("cmd 2>&1 >>out 2 >x 2>err").unwrap();
        let c = &s[0].pipeline[0];
        assert_eq!(c.words, [lit("cmd"), lit("2")]);
        assert_eq!(c.redirs[0], Redir::Dup { from: 2, to: 1 });
        assert_eq!(c.redirs.len(), 4);
    }

    #[test]
    fn incomplet_ou_faux() {
        for s in ["echo 'a", "echo \"a", "a |", "a &&", "echo $(b"] {
            assert!(matches!(p(s), Err(ParseError::Incomplete(_))), "{s}");
        }
        for s in ["| a", "a ;; b", "a >", "a && b &", "a | ; b"] {
            assert!(matches!(p(s), Err(ParseError::Syntax(_))), "{s}");
        }
        assert_eq!(p("  # rien").unwrap(), []);
    }

    #[test]
    fn alias_recursif() {
        let a = HashMap::from([("ls".into(), "ls -l".into()), ("ll".into(), "ls -a".into())]);
        let s = parse("ll x | ls", &a).unwrap();
        assert_eq!(s[0].pipeline[0].words, [lit("ls"), lit("-l"), lit("-a"), lit("x")]);
        assert_eq!(s[0].pipeline[1].words, [lit("ls"), lit("-l")]);
    }

    #[test]
    fn affectations() {
        let s = p("A=1 B=\"x y\" cmd C=3").unwrap();
        let c = &s[0].pipeline[0];
        assert_eq!(c.assigns.len(), 2);
        assert_eq!(c.words.len(), 2);
    }
}
