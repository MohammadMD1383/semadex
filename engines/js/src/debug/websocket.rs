//! A WebSocket client for Node's inspector, which listens on this machine only.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::TcpStream;

/// Connects to `ws://host:port/path`.
pub fn connect(url: &str) -> Result<TcpStream> {
    let bad = || Error::new(ErrorKind::InvalidInput, format!("not an inspector: {url}"));
    let (host, path) = url.strip_prefix("ws://").and_then(|u| u.split_once('/')).ok_or_else(bad)?;
    let mut s = TcpStream::connect(host)?;
    s.set_nodelay(true)?;
    // The key only proves that the other side speaks WebSocket, which the inspector does.
    write!(s, "GET /{path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: c2VtYWRleC1kZWJ1Z2dlcg==\r\nSec-WebSocket-Version: 13\r\n\r\n")?;
    let mut head = Vec::new();
    let mut b = [0];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b)?;
        head.push(b[0]);
        if head.len() > 8192 {
            return Err(bad());
        }
    }
    if head.starts_with(b"HTTP/1.1 101") { Ok(s) } else { Err(bad()) }
}

pub fn send(s: &mut impl Write, text: &str) -> Result<()> {
    let n = text.len();
    let mut out = vec![0x81];
    match n {
        0..126 => out.push(0x80 | n as u8),
        126..65536 => {
            out.push(0x80 | 126);
            out.extend((n as u16).to_be_bytes());
        }
        _ => {
            out.push(0x80 | 127);
            out.extend((n as u64).to_be_bytes());
        }
    }
    // A client has to mask what it sends; a mask of zeros leaves it as it is.
    out.extend([0; 4]);
    out.extend(text.as_bytes());
    s.write_all(&out)
}

/// The next message, or `None` when the other side is gone.
pub fn receive(s: &mut impl Read) -> Option<String> {
    let mut message = Vec::new();
    loop {
        let mut head = [0; 2];
        s.read_exact(&mut head).ok()?;
        let mut n = u64::from(head[1] & 0x7f);
        if n == 126 {
            let mut b = [0; 2];
            s.read_exact(&mut b).ok()?;
            n = u64::from(u16::from_be_bytes(b));
        } else if n == 127 {
            let mut b = [0; 8];
            s.read_exact(&mut b).ok()?;
            n = u64::from_be_bytes(b);
        }
        let from = message.len();
        s.take(n).read_to_end(&mut message).ok()?;
        if (message.len() - from) as u64 != n {
            return None;
        }
        match head[0] & 0x0f {
            8 => return None,
            // Pings and pongs carry nothing.
            9 | 10 => message.truncate(from),
            _ if head[0] & 0x80 != 0 => return String::from_utf8(message).ok(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_messages_survive() {
        for n in [5, 200, 70_000] {
            let text = "x".repeat(n);
            let mut wire = Vec::new();
            send(&mut wire, &text).unwrap();
            // What arrives from the inspector has no mask.
            let mask = wire.len() - n - 4;
            wire.drain(mask..mask + 4);
            wire[1] &= 0x7f;
            assert_eq!(receive(&mut wire.as_slice()).as_deref(), Some(text.as_str()));
        }
    }
}
