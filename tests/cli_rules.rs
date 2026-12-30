//! `--rules`, on the real binary.
#![allow(unused_crate_dependencies)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::{Command, Stdio},
};

const DOCUMENT: &str = "/v1/projects/p/databases/(default)/documents/";

fn rules_file(name: &str, content: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    fs::write(&path, content).unwrap();
    path
}

fn emulator(rules: &PathBuf) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_firestore-emulator"));
    command
        .env_clear()
        .args(["--host-port", "127.0.0.1:0", "--rules"])
        .arg(rules)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// The status line of the answer.
fn get(address: &str, path: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET {DOCUMENT}{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer.lines().next().unwrap().to_owned()
}

#[test]
fn rules_apply_from_the_first_request() {
    let rules = rules_file(
        "good.rules",
        "service cloud.firestore { match /databases/{d}/documents {
           match /open/{id} { allow read; }
         } }",
    );
    let mut child = emulator(&rules).spawn().unwrap();
    let address = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|line| {
            line.strip_prefix("Firestore emulator listening on ")
                .map(str::to_owned)
        });
    let answers = address.map(|address| [get(&address, "open/a"), get(&address, "closed/a")]);
    child.kill().unwrap();
    child.wait().unwrap();
    let [open, closed] = answers.expect("the emulator starts");
    assert!(open.contains("404"), "{open}");
    assert!(closed.contains("403"), "{closed}");
}

#[test]
fn a_file_that_cannot_be_used_stops_the_start() {
    let broken = rules_file("broken.rules", "service cloud.firestore {");
    let missing = PathBuf::from("does-not-exist.rules");
    for (path, reason) in [(broken, "L1:"), (missing, "No such file")] {
        let output = emulator(&path).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
    }
}
