use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::exit;

fn main() {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if args.len() > 1 || args.first().is_some_and(|a| a.as_os_str() == "--help") {
        eprintln!("Usage : red [fichier]");
        exit(2);
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("red: il faut un terminal");
        exit(1);
    }
    if let Err(e) = rsh::editor::run(args.first().map(PathBuf::as_path)) {
        eprintln!("red: {e}");
        exit(1);
    }
}
