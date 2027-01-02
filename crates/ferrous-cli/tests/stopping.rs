//! Statements that are stopped, by `--timeout` and by Ctrl-C.

use std::process::{Command, Output};

const NUMBERS: &str = "CREATE TABLE n (i INTEGER); INSERT INTO n WITH RECURSIVE up (i) AS \
    (SELECT 1 UNION ALL SELECT i + 1 FROM up WHERE i < 500) SELECT i FROM up;";
const EVERY: &str = "INSERT INTO n SELECT a.i FROM n a CROSS JOIN n b CROSS JOIN n c;";

/// A directory of its own for a test, which is deleted after it.
struct Dir(std::path::PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let name = format!("ferrous_stopping_{}_{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn shell(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_statement_that_runs_for_too_long_fails_and_changes_nothing() {
    let dir = Dir::new("timeout");
    let db = dir.file("a.ferrous");
    let made = shell(&[&db, "-c", NUMBERS]);
    assert!(made.status.success(), "{made:?}");

    let stopped = shell(&[&db, "--timeout", "100", "-c", EVERY]);
    assert_eq!(stopped.status.code(), Some(1));
    let said = String::from_utf8(stopped.stderr).unwrap();
    assert!(said.contains("timeout_ms (100)"), "{said}");
    assert!(said.contains("Hint: "), "{said}");

    let json = shell(&[&db, "--json", "--timeout=100", "-c", EVERY]);
    let said = String::from_utf8(json.stdout).unwrap();
    assert!(said.contains("\"code\":\"FERROUS_ERR_LIMIT\""), "{said}");

    let count = shell(&[&db, "--timeout=10000", "-c", "SELECT COUNT(*) FROM n"]);
    let said = String::from_utf8(count.stdout).unwrap();
    assert!(said.contains("500"), "{said}");
}

#[test]
fn a_timeout_is_a_number_of_milliseconds() {
    for args in [
        &["--timeout"][..],
        &["--timeout", "0"],
        &["--timeout=-5"],
        &["--timeout=1s"],
        &["--timeout="],
    ] {
        let refused = shell(args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        let said = String::from_utf8(refused.stderr).unwrap();
        assert!(said.contains("milliseconds above 0"), "{args:?}: {said}");
    }
}

/// `script` gives the shell a terminal, where a byte 3 is what Ctrl-C types.
#[cfg(target_os = "linux")]
#[test]
fn ctrl_c_stops_the_statement_and_then_the_shell() {
    use std::{
        io::{Read, Write},
        process::{Child, Stdio},
        sync::mpsc::{channel, Receiver},
        thread,
        time::{Duration, Instant},
    };

    struct Terminal {
        child: Child,
        said: Receiver<Vec<u8>>,
        text: String,
    }

    impl Terminal {
        fn type_in(&mut self, text: &str) {
            let stdin = self.child.stdin.as_mut().unwrap();
            stdin.write_all(text.as_bytes()).unwrap();
            stdin.flush().unwrap();
        }

        /// Waits until the shell says `text`. What it said before that is not
        /// looked at again.
        fn wait_for(&mut self, text: &str) -> String {
            let started = Instant::now();
            loop {
                if let Some(at) = self.text.find(text) {
                    let rest = self.text.split_off(at + text.len());
                    return std::mem::replace(&mut self.text, rest);
                }
                let left = Duration::from_secs(20).saturating_sub(started.elapsed());
                let more = self.said.recv_timeout(left);
                let more = more.unwrap_or_else(|_| panic!("no {text:?} in {:?}", self.text));
                self.text.push_str(&String::from_utf8_lossy(&more));
            }
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    let dir = Dir::new("ctrl_c");
    let db = dir.file("a.ferrous");
    let script = dir.file("script.sql");
    std::fs::write(&script, format!("{EVERY}\nDELETE FROM n;\n")).unwrap();
    let command = format!("'{}' '{db}'", env!("CARGO_BIN_EXE_ferrousdb"));
    let started = Command::new("script")
        .args(["-q", "-f", "-e", "-c", &command, "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let Ok(mut child) = started else {
        eprintln!("not tested: there is no `script` here");
        return;
    };
    let mut stdout = child.stdout.take().unwrap();
    let (say, said) = channel();
    thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(read @ 1..) = stdout.read(&mut bytes) {
            if say.send(bytes[..read].to_vec()).is_err() {
                return;
            }
        }
    });
    let mut terminal = Terminal {
        child,
        said,
        text: String::new(),
    };

    terminal.wait_for("sql> ");
    for line in NUMBERS.split_inclusive(';') {
        terminal.type_in(&format!("{}\n", line.trim()));
        terminal.wait_for("sql> ");
    }
    terminal.type_in("BEGIN;\n");
    terminal.wait_for("sql> ");
    terminal.type_in("INSERT INTO n VALUES (501);\n");
    terminal.wait_for("sql> ");
    // A statement, one of two in a line, and one of a file: what comes after
    // it in the line or the file is not run, and the transaction goes on.
    for typed in [
        format!("{EVERY}\n"),
        format!("{EVERY} DELETE FROM n;\n"),
        format!(".read {script}\n"),
    ] {
        terminal.type_in(&typed);
        thread::sleep(Duration::from_millis(400));
        terminal.type_in("\x03");
        let said = terminal.wait_for("sql> ");
        assert!(said.contains("interrupted"), "{typed}: {said}");
        terminal.type_in("SELECT 'rows', COUNT(*) FROM n;\n");
        let said = terminal.wait_for("(1 row)");
        assert!(said.contains("501"), "{typed}: {said}");
        terminal.wait_for("sql> ");
    }
    terminal.type_in("COMMIT;\n");
    terminal.wait_for("sql> ");

    // With nothing running it ends the shell.
    terminal.type_in("\x03");
    let status = terminal.child.wait().unwrap();
    assert_eq!(status.code(), Some(128 + 2));
    let count = shell(&[&db, "-c", "SELECT COUNT(*) FROM n"]);
    assert!(String::from_utf8(count.stdout).unwrap().contains("501"));
}
