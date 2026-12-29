//! Coloration syntaxique légère, ligne par ligne.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Keyword,
    Text,
    Comment,
    Number,
}

impl Style {
    pub fn ansi(self) -> &'static str {
        match self {
            Style::Plain => "39",
            Style::Keyword => "35",
            Style::Text => "32",
            Style::Comment => "90",
            Style::Number => "33",
        }
    }
}

pub struct Language {
    pub name: &'static str,
    extensions: &'static [&'static str],
    line_comment: &'static str,
    block_comment: Option<(&'static str, &'static str)>,
    quotes: &'static str,
    keywords: &'static str,
}

const C_BLOCK: Option<(&str, &str)> = Some(("/*", "*/"));

const LANGUAGES: &[Language] = &[
    Language {
        name: "Rust",
        extensions: &["rs"],
        line_comment: "//",
        block_comment: C_BLOCK,
        quotes: "\"",
        keywords: "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while",
    },
    Language {
        name: "C/C++",
        extensions: &["c", "h", "cpp", "hpp", "cc", "cs", "java"],
        line_comment: "//",
        block_comment: C_BLOCK,
        quotes: "\"'",
        keywords: "auto bool break case catch char class const continue default delete do double else enum extern false final float for if import int long namespace new null nullptr package private protected public return short signed sizeof static string struct switch template this throw true try typedef union unsigned using var virtual void volatile while",
    },
    Language {
        name: "JavaScript",
        extensions: &["js", "mjs", "ts", "jsx", "tsx", "json"],
        line_comment: "//",
        block_comment: C_BLOCK,
        quotes: "\"'`",
        keywords: "async await break case catch class const continue default delete do else export extends false finally for from function if import in instanceof interface let new null of return static super switch this throw true try type typeof undefined var void while yield",
    },
    Language {
        name: "Python",
        extensions: &["py"],
        line_comment: "#",
        block_comment: None,
        quotes: "\"'",
        keywords: "False None True and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield",
    },
    Language {
        name: "Configuration",
        extensions: &["toml", "yaml", "yml"],
        line_comment: "#",
        block_comment: None,
        quotes: "\"'",
        keywords: "true false null",
    },
    Language {
        name: "Shell",
        extensions: &["rshrc", "rsh", "sh", "bashrc"],
        line_comment: "#",
        block_comment: None,
        quotes: "\"'",
        keywords: "alias cat cd cp echo edit env exit export ls mkdir mv pwd rm source touch unalias unset",
    },
];

pub fn detect(path: &Path) -> Option<&'static Language> {
    let name = path.file_name()?.to_str()?.to_lowercase();
    let ext = name.rsplit('.').next()?;
    LANGUAGES.iter().find(|l| l.extensions.contains(&ext))
}

fn starts(line: &[char], at: usize, s: &str) -> bool {
    !s.is_empty() && s.chars().enumerate().all(|(i, c)| line.get(at + i) == Some(&c))
}

/// Colore une ligne. `in_block` : elle commence dans un commentaire de bloc.
/// Renvoie aussi l'état pour la ligne suivante.
pub fn highlight(lang: &Language, line: &[char], mut in_block: bool) -> (Vec<Style>, bool) {
    let mut out = vec![Style::Plain; line.len()];
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = 0;
    while i < line.len() {
        let from = i;
        let style;
        if let (true, Some((_, close))) = (in_block, lang.block_comment) {
            style = Style::Comment;
            while i < line.len() && !starts(line, i, close) {
                i += 1;
            }
            if i < line.len() {
                i += close.len();
                in_block = false;
            }
        } else if starts(line, i, lang.line_comment) {
            style = Style::Comment;
            i = line.len();
        } else if let Some((open, _)) = lang.block_comment.filter(|(o, _)| starts(line, i, o)) {
            style = Style::Comment;
            i += open.len();
            in_block = true;
        } else if lang.quotes.contains(line[i]) {
            style = Style::Text;
            let q = line[i];
            i += 1;
            while i < line.len() && line[i] != q {
                i += if line[i] == '\\' { 2 } else { 1 };
            }
            i = (i + 1).min(line.len());
        } else if line[i] == '\'' {
            // Rust : 'a' est un caractère, 'a tout court une durée de vie.
            let end = match line.get(i + 1) {
                Some('\\') => (i + 3..line.len()).find(|&j| line[j] == '\''),
                Some(_) => (line.get(i + 2) == Some(&'\'')).then_some(i + 2),
                None => None,
            };
            style = if end.is_some() { Style::Text } else { Style::Plain };
            i = end.unwrap_or(i) + 1;
        } else if word(line[i]) {
            let digit = line[i].is_ascii_digit();
            while i < line.len() && (word(line[i]) || digit && line[i] == '.' && line.get(i + 1).is_some_and(char::is_ascii_digit)) {
                i += 1;
            }
            let w: String = line[from..i].iter().collect();
            style = if digit {
                Style::Number
            } else if lang.keywords.split(' ').any(|k| k == w) {
                Style::Keyword
            } else {
                Style::Plain
            };
        } else {
            style = Style::Plain;
            i += 1;
        }
        out[from..i].fill(style);
    }
    (out, in_block)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(ext: &str, s: &str, block: bool) -> (String, bool) {
        let l = detect(Path::new(&format!("x.{ext}"))).unwrap();
        let (v, b) = highlight(l, &s.chars().collect::<Vec<_>>(), block);
        let code = |s: &Style| match s {
            Style::Plain => '.',
            Style::Keyword => 'k',
            Style::Text => 's',
            Style::Comment => 'c',
            Style::Number => 'n',
        };
        (v.iter().map(code).collect(), b)
    }

    #[test]
    fn rust() {
        assert_eq!(run("rs", "let x = 1.5; // a", false).0, "kkk.....nnn..cccc");
        assert_eq!(run("rs", "&'a 'b' '\\n'", false).0, "....sss.ssss");
        assert_eq!(run("rs", "x /* a", false), ("..cccc".into(), true));
        assert_eq!(run("rs", "a */ fn", true), ("cccc.kk".into(), false));
    }

    #[test]
    fn chaine_non_fermee() {
        assert_eq!(run("py", "a \"b\\", false).0, "..sss");
        assert_eq!(run("rs", "'", false).0, ".");
    }
}
