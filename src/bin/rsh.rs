use rsh::shell::Shell;
use rsh::term::{decode, CodePage};
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::process::exit;

const USAGE: &str = "Usage : rsh                     shell interactif
        rsh script [arguments]  exécute un script
        rsh -c commande [arguments]";

fn main() {
    let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    let code = match args.get(1).map(String::as_str) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            0
        }
        Some("-c") => match args.get(2) {
            Some(cmd) => {
                let mut a = vec![args[0].clone()];
                a.extend_from_slice(&args[3..]);
                Shell::new(a).run_script(cmd, "rsh -c")
            }
            None => {
                eprintln!("{USAGE}");
                2
            }
        },
        Some(script) => {
            let mut sh = Shell::new(args[1..].to_vec());
            let code = sh.source(Path::new(script));
            sh.exit.unwrap_or(code)
        }
        None if io::stdin().is_terminal() && io::stdout().is_terminal() => {
            Shell::new(args).interactive().unwrap_or_else(|e| {
                eprintln!("rsh: {e}");
                1
            })
        }
        None => {
            let mut text = Vec::new();
            if let Err(e) = io::stdin().read_to_end(&mut text) {
                eprintln!("rsh: {e}");
                exit(1);
            }
            Shell::new(args).run_script(&decode(&text, CodePage::Oem), "stdin")
        }
    };
    exit(code);
}
