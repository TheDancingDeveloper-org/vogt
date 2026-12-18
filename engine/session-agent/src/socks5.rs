//! Synchronous SOCKS5 (no-auth) stdin/stdout relay for `vogt-tailnet-connect`.
//!
//! Sends the destination name unresolved (`atyp = 3`) so the tailnet proxy
//! resolves it rather than the pod. Exits 255 on any failure, matching what
//! `ssh` expects of a failed `ProxyCommand`.

use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    process::ExitCode,
    thread,
    time::Duration,
};

const DEFAULT_PROXY_HOST: &str = "vogt-dev-engine.vogt-dev.svc";
const DEFAULT_PROXY_PORT: u16 = 1055;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const BUF_SIZE: usize = 65_536;

fn die(msg: &str) -> ! {
    let _ = writeln!(io::stderr(), "vogt-tailnet-connect: {msg}");
    std::process::exit(255);
}

fn recv_exact(stream: &mut TcpStream, buf: &mut [u8]) {
    if let Err(err) = stream.read_exact(buf) {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            die("proxy closed the connection during the SOCKS5 handshake");
        }
        die(&format!("handshake with the tailnet proxy failed: {err}"));
    }
}

fn connect_with_timeout(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let mut last_err = None;
    let addrs = (host, port).to_socket_addrs()?;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "could not resolve proxy address",
        )
    }))
}

/// Perform the SOCKS5 no-auth handshake over an already-connected stream.
pub fn handshake(stream: &mut TcpStream, host: &str, port: u16) -> Result<(), String> {
    stream
        .write_all(&[0x05, 0x01, 0x00])
        .map_err(|e| format!("handshake with the tailnet proxy failed: {e}"))?;
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            "proxy closed the connection during the SOCKS5 handshake".to_string()
        } else {
            format!("handshake with the tailnet proxy failed: {e}")
        }
    })?;
    if method != [0x05, 0x00] {
        return Err("proxy refused the no-auth SOCKS5 method".to_string());
    }
    let name = host.as_bytes();
    if name.len() > 255 {
        return Err("host name too long".to_string());
    }
    let mut req = Vec::with_capacity(7 + name.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, name.len() as u8]);
    req.extend_from_slice(name);
    req.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&req)
        .map_err(|e| format!("handshake with the tailnet proxy failed: {e}"))?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            "proxy closed the connection during the SOCKS5 handshake".to_string()
        } else {
            format!("handshake with the tailnet proxy failed: {e}")
        }
    })?;
    if head[0] != 5 || head[1] != 0 {
        return Err(format!(
            "proxy could not connect to {host}:{port} (SOCKS5 reply {})",
            head[1]
        ));
    }
    let addr_len: usize = match head[3] {
        1 => 4,
        3 => {
            let mut len = [0u8; 1];
            recv_exact(stream, &mut len);
            usize::from(len[0])
        }
        4 => 16,
        atyp => {
            return Err(format!("proxy sent an unknown SOCKS5 address type {atyp}"));
        }
    };
    let mut rest = vec![0u8; addr_len + 2];
    stream.read_exact(&mut rest).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            "proxy closed the connection during the SOCKS5 handshake".to_string()
        } else {
            format!("handshake with the tailnet proxy failed: {e}")
        }
    })?;
    Ok(())
}

/// CLI entrypoint for `vogt-session-agent socks5-connect HOST PORT [PROXY_HOST PROXY_PORT]`.
pub fn run_cli(args: &[String]) -> ExitCode {
    if args.len() != 2 && args.len() != 4 {
        die("usage: vogt-session-agent socks5-connect HOST PORT [PROXY_HOST PROXY_PORT]");
    }
    let host = &args[0];
    let port: u16 = args[1]
        .parse()
        .unwrap_or_else(|_| die(&format!("invalid port: {}", args[1])));
    let (proxy_host, proxy_port) = if args.len() == 4 {
        let p: u16 = args[3]
            .parse()
            .unwrap_or_else(|_| die(&format!("invalid proxy port: {}", args[3])));
        (args[2].as_str(), p)
    } else {
        (DEFAULT_PROXY_HOST, DEFAULT_PROXY_PORT)
    };

    let mut stream = connect_with_timeout(proxy_host, proxy_port, HANDSHAKE_TIMEOUT)
        .unwrap_or_else(|err| {
            die(&format!(
                "cannot reach the tailnet proxy {proxy_host}:{proxy_port}: {err}"
            ))
        });

    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    if let Err(msg) = handshake(&mut stream, host, port) {
        die(&msg);
    }

    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);

    let mut read_half = stream
        .try_clone()
        .unwrap_or_else(|err| die(&format!("cannot clone proxy socket: {err}")));

    thread::spawn(move || {
        let mut stdout = io::stdout().lock();
        let mut buf = vec![0u8; BUF_SIZE];
        loop {
            match read_half.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                        break;
                    }
                }
            }
        }
        let _ = stdout.flush();
        std::process::exit(0);
    });

    let mut stdin = io::stdin().lock();
    let mut buf = vec![0u8; BUF_SIZE];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
    // stdin is done: give the far side a moment to drain, then leave.
    thread::sleep(Duration::from_secs(2));
    ExitCode::SUCCESS
}
