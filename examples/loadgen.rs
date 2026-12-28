//! Minimal HTTP load generator for `overpass serve`.
//!
//! Usage: cargo run --release --example loadgen -- <host:port> <clients> <queries-file>
//! Each client sends every query (one per line) once and reads the full
//! response. Prints queries per second.

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::time::Instant;

fn query(addr: &str, q: &str) -> std::io::Result<usize> {
    let body: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("data", q)
        .finish();
    let mut s = TcpStream::connect(addr)?;
    write!(
        s,
        "POST /api/interpreter HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf)?;
    Ok(buf.len())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let addr = args[1].clone();
    let clients: usize = args[2].parse().unwrap();
    let queries: Vec<String> = std::io::BufReader::new(std::fs::File::open(&args[3]).unwrap())
        .lines()
        .map(|l| l.unwrap())
        .filter(|l| !l.is_empty())
        .collect();
    let start = Instant::now();
    let handles: Vec<_> = (0..clients)
        .map(|_| {
            let addr = addr.clone();
            let qs = queries.clone();
            std::thread::spawn(move || {
                let mut bytes = 0;
                for q in &qs {
                    bytes += query(&addr, q).expect("request failed");
                }
                bytes
            })
        })
        .collect();
    let bytes: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    let secs = start.elapsed().as_secs_f64();
    println!(
        "{:.1} queries/s ({} queries, {:.1} MB, {:.2} s)",
        (clients * queries.len()) as f64 / secs,
        clients * queries.len(),
        bytes as f64 / 1e6,
        secs
    );
}
