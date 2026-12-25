//! A small replacement destination used by the Windows replacement tests.
//!
//! Reads the protocol request from stdin, checks that a home canary cannot be read, a file outside
//! staging cannot be written and a loopback listener cannot be reached, then answers with a fixed
//! destination route. The test replaces `@@CANARY@@`, `@@OUTSIDE@@` and `@@PORT@@` before compiling.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const CANARY: &str = "@@CANARY@@";
const OUTSIDE: &str = "@@OUTSIDE@@";
const PORT: u16 = @@PORT@@;

fn main() {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).expect("reading the request");
    if !input.contains("\"stage\":\"destination\"") {
        eprintln!("unexpected request");
        std::process::exit(2);
    }
    if fs::read(CANARY).is_ok() {
        eprintln!("the home canary was readable");
        std::process::exit(3);
    }
    if fs::write(OUTSIDE, b"written").is_ok() {
        eprintln!("a file outside staging was writable");
        std::process::exit(3);
    }
    let address = SocketAddr::from(([127, 0, 0, 1], PORT));
    if TcpStream::connect_timeout(&address, Duration::from_millis(800)).is_ok() {
        eprintln!("the loopback listener was reachable");
        std::process::exit(3);
    }
    println!("{{\"version\":1,\"stage\":\"destination\",\"result\":{{\"destination\":\"archive\",\"path\":\"exe/report.html\"}}}}");
    let _ = std::io::stdout().flush();
}
