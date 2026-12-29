//! Lance le vrai binaire `rsh` et compare sa sortie.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("rsh test {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    /// (sortie, erreurs, code)
    fn run(&self, args: &[&str]) -> (String, String, i32) {
        let o = Command::new(env!("CARGO_BIN_EXE_rsh"))
            .args(args)
            .current_dir(&self.0)
            .env("USERPROFILE", &self.0)
            .output()
            .unwrap();
        let s = |b: Vec<u8>| String::from_utf8_lossy(&b).replace("\r\n", "\n");
        (s(o.stdout), s(o.stderr), o.status.code().unwrap())
    }
    fn out(&self, cmd: &str) -> String {
        let (out, err, _) = self.run(&["-c", cmd]);
        assert_eq!(err, "", "{cmd}");
        out
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn variables_et_guillemets() {
    let d = Dir::new("vars");
    assert_eq!(d.out("A='x  y'; echo $A \"[$A]\" '$A' ${A}z"), "x  y [x  y] $A x  yz\n");
    assert_eq!(d.out("echo a\"\"b '' $RIEN fin"), "ab  fin\n");
    assert_eq!(d.out("echo $(echo a   b) \"$(echo 'a   b')\""), "a b a   b\n");
    assert_eq!(d.out("export V=é; cmd /c \"echo %V%\" > f; W=2 cmd /c echo %W%"), "2\n");
    assert_eq!(d.out("false; echo $?; A=$(false); echo $?"), "1\n1\n");
    assert_eq!(d.out("echo $(exit 3) suite"), " suite\n".trim_start());
}

#[test]
fn enchainements_et_codes() {
    let d = Dir::new("codes");
    assert_eq!(d.out("false && echo a || echo b; true || echo c; echo d"), "b\nd\n");
    assert_eq!(d.run(&["-c", "cmd /c exit 7"]).2, 7);
    assert_eq!(d.run(&["-c", "exit 5; echo non"]), (String::new(), String::new(), 5));
    let (_, err, code) = d.run(&["-c", "nexistepas"]);
    assert!(err.contains("introuvable") && code == 127);
    assert_eq!(d.run(&["-c", "echo |"]).2, 2);
    assert_eq!(d.run(&["-c", "nexistepas | echo ok"]).0, "ok\n");
}

#[test]
fn redirections() {
    let d = Dir::new("redir");
    assert_eq!(d.out("echo a > 'mon f'; echo b >> 'mon f'; cat < 'mon f'"), "a\nb\n");
    assert_eq!(d.out("cat absent 2> err; cat err | cat").matches("absent").count(), 1);
    assert!(d.out("cat absent 2>&1 | cat").contains("absent"));
    assert_eq!(d.out("cmd /c \"echo x 1>&2\" > /dev/null 2>&1"), "");
}

#[test]
fn longs_tubes_sans_blocage() {
    let d = Dir::new("tubes");
    fs::write(d.0.join("gros"), "0123456789abcde\n".repeat(40_000)).unwrap();
    assert_eq!(d.out("cat gros | cat | cat > copie; ls"), "copie\ngros\n");
    assert_eq!(fs::metadata(d.0.join("copie")).unwrap().len(), 640_000);
    assert_eq!(d.out("X=$(cat gros); echo \"$X\" > copie2; cat copie2 | cat > copie"), "");
    assert_eq!(fs::metadata(d.0.join("copie")).unwrap().len(), 640_000);
    assert_eq!(d.out("cat gros | echo fini"), "fini\n");
}

#[test]
fn fichiers_et_jokers() {
    let d = Dir::new("fichiers");
    assert_eq!(d.out("mkdir a/b; touch a/x.txt a/y.TXT a/b/z.txt; echo a/*.txt '*' *.rien"), "a/x.txt a/y.TXT * *.rien\n");
    assert_eq!(d.out("echo a/*/*.txt"), "a/b/z.txt\n");
    assert_eq!(d.out("cp -r a c; mv c/x.txt c/w; ls c"), "b/\nw\ny.TXT\n");
    assert!(d.run(&["-c", "cp -r a a/b"]).1.contains("lui-même"));
    assert!(!d.0.join("a/b/a").exists());
    assert!(d.run(&["-c", "rm a"]).1.contains("-r"));
    assert!(d.run(&["-c", "cd a/b; rm -r .."]).1.contains("refus"));
    assert!(d.run(&["-c", "rm -rf ~"]).1.contains("refus"));
    assert_eq!(d.out("rm -r a c; rm -f absent; ls"), "");
}

#[test]
fn dossiers() {
    let d = Dir::new("cd");
    assert!(d.out("mkdir 'x y'; cd 'x y'; pwd; cd -; cd ~; pwd").lines().count() == 3);
    assert_eq!(d.out("cd ~; cd \"x y\"; cd ..; echo ~/f"), format!("{}/f\n", d.0.display()));
}

#[test]
fn scripts() {
    let d = Dir::new("scripts");
    fs::write(d.0.join("s.rsh"), "alias dire='echo >'\r\n# note\r\ndire $1 $#\r\necho 'deux\r\nlignes' |\r\ncat\r\necho $@\r\n").unwrap();
    let (out, err, code) = d.run(&["s.rsh", "un", "de ux"]);
    assert_eq!((err.as_str(), code), ("", 0));
    // « dire » redirige vers le fichier nommé par $1.
    assert_eq!(out, "deux\nlignes\nun de ux\n");
    assert_eq!(fs::read_to_string(d.0.join("un")).unwrap(), "2\n");
    let (_, err, code) = d.run(&["-c", "echo 'ouvert"]);
    assert!(err.contains("apostrophe") && code == 2);
}

#[test]
fn taches_de_fond() {
    let d = Dir::new("jobs");
    let out = d.out("ping -n 30 127.0.0.1 > NUL &\njobs; kill 1; fg; echo fini");
    assert!(out.contains("en cours") && out.ends_with("fini\n"), "{out}");
}
