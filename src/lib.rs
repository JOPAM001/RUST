//! Shell et éditeur de texte écrits avec la seule bibliothèque standard.

#[cfg(not(windows))]
compile_error!("rsh ne prend en charge que Windows : voir src/term.rs pour la partie à porter.");

pub mod builtins;
pub mod complete;
pub mod editor;
pub mod highlight;
pub mod line;
pub mod parser;
pub mod shell;
pub mod term;
