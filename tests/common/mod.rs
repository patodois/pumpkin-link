//! A guest written by hand on raw sockets, for tests of the real `Bridge` as a host. Used by several test
//! files, and each uses part of it.
#![allow(dead_code)]

use pumpkin_link::bridge::{Bridge, GuestSink, NoGuests, PlayerSample, Tick, Worlds};
use rewrite_bridge::link::{
    Control, Datagram, Header, Hello, RECV_BUFFER_BYTES, decode_datagram, encode_datagram, now_us,
};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

pub fn localhost(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// Asks the system for the UDP receive buffer that contract section 2 says a receiver should ask for
/// (`RECV_BUFFER_BYTES`), as the link does for its own socket, so that a raw peer receives like a conforming one.
/// Best effort: the system may grant less, and the answer is not read. Without it the socket keeps the system's
/// default (64 KiB on Windows), which holds fewer datagrams than the collision burst a host sends in one poll when
/// its own request was granted (section 9.5).
pub fn request_recv_buffer(udp: &UdpSocket) {
    let bytes = i32::try_from(RECV_BUFFER_BYTES).unwrap_or(i32::MAX);
    if let Some((level, name)) = so_rcvbuf() {
        set_socket_option(udp, level, name, bytes);
    }
}

/// `(SOL_SOCKET, SO_RCVBUF)` where the values are known (libc is not a dependency of the tests, so they are spelled
/// out here; on WASI they are wasi-libc's, which passes the request to the host); `None` elsewhere, Linux on MIPS and
/// SPARC included, and the socket keeps the system's default.
fn so_rcvbuf() -> Option<(i32, i32)> {
    let bsd_values = cfg!(any(
        windows,
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ));
    let linux = cfg!(any(target_os = "linux", target_os = "android"));
    let linux_other_values = cfg!(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6",
        target_arch = "sparc",
        target_arch = "sparc64"
    ));
    if bsd_values {
        Some((0xffff, 0x1002))
    } else if linux && !linux_other_values {
        Some((1, 8))
    } else if cfg!(target_os = "wasi") {
        Some((0x7fff_ffff, 8))
    } else {
        None
    }
}

/// `setsockopt` from the C library the standard library already links (`ws2_32` on Windows, wasi-libc on WASI).
#[cfg(any(unix, target_os = "wasi"))]
fn set_socket_option(udp: &UdpSocket, level: i32, name: i32, value: i32) {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
    }
    // SAFETY: a valid socket descriptor and a pointer to an i32 that lives through the call, `len` its size.
    unsafe {
        setsockopt(
            udp.as_raw_fd(),
            level,
            name,
            &raw const value,
            size_of::<i32>() as u32,
        );
    }
}

#[cfg(windows)]
fn set_socket_option(udp: &UdpSocket, level: i32, name: i32, value: i32) {
    use std::os::windows::io::AsRawSocket;
    unsafe extern "system" {
        fn setsockopt(s: usize, level: i32, name: i32, value: *const i32, len: i32) -> i32;
    }
    // SAFETY: a valid socket and a pointer to an i32 that lives through the call, `len` its size.
    unsafe {
        setsockopt(
            udp.as_raw_socket() as usize,
            level,
            name,
            &raw const value,
            size_of::<i32>() as i32,
        );
    }
}

#[cfg(not(any(unix, windows, target_os = "wasi")))]
fn set_socket_option(_: &UdpSocket, _: i32, _: i32, _: i32) {}

/// One server tick of `b`, with no players and no world, then a short pause.
pub fn tick(b: &mut Bridge) {
    tick_with(b, &[], &mut pumpkin_link::bridge::NoWorlds, &mut NoGuests);
}

/// One server tick of `b` with the given players and world.
pub fn tick_with(
    b: &mut Bridge,
    players: &[PlayerSample],
    worlds: &mut dyn Worlds,
    guests: &mut dyn GuestSink,
) {
    b.tick(Tick {
        now: Instant::now(),
        players,
        worlds,
        guests,
    });
    std::thread::sleep(Duration::from_millis(3));
}

pub struct RawGuest {
    /// What the host said in its `hello`.
    pub host: Hello,
    pub tcp: TcpStream,
    pub udp: UdpSocket,
    pub session: u32,
    seq: u32,
}

impl RawGuest {
    /// Connects to the bridge (a host) and completes the handshake by hand, ticking the bridge meanwhile.
    pub fn connect(b: &mut Bridge) -> Self {
        Self::connect_as(b, "raw")
    }

    /// The same, announcing `game` in the `hello`.
    pub fn connect_as(b: &mut Bridge, game: &str) -> Self {
        let port = b.control_port().unwrap();
        let mut tcp = TcpStream::connect(localhost(port)).unwrap();
        tcp.set_nonblocking(true).unwrap();
        let udp = UdpSocket::bind(localhost(0)).unwrap();
        request_recv_buffer(&udp);
        udp.set_nonblocking(true).unwrap();
        let hello = format!(
            "{{\"type\":\"hello\",\"role\":\"guest\",\"game\":{},\"protocol\":1,\"min_protocol\":1,\
             \"udp_port\":{},\"heartbeat_ms\":250,\"timeout_ms\":2000}}\n",
            serde_json::to_string(game).unwrap(),
            udp.local_addr().unwrap().port()
        );
        tcp.write_all(hello.as_bytes()).unwrap();
        let mut text = String::new();
        let end = Instant::now() + Duration::from_secs(5);
        let host = loop {
            tick(b);
            let mut buf = [0u8; 1024];
            if let Ok(n) = tcp.read(&mut buf) {
                text.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            if text.contains('\n') {
                match Control::parse(text.lines().next().unwrap()).unwrap() {
                    Control::Hello(h) => break h,
                    other => panic!("{other:?}"),
                }
            }
            assert!(Instant::now() < end, "no hello from the host");
        };
        udp.connect(localhost(host.udp_port)).unwrap();
        Self {
            session: host.session.unwrap(),
            host,
            tcp,
            udp,
            seq: 0,
        }
    }

    pub fn write_line(&mut self, line: &str) {
        self.tcp.write_all(line.as_bytes()).unwrap();
    }

    pub fn datagram(&mut self, body: &Datagram) {
        let header = Header {
            version: 1,
            flags: 0,
            session: self.session,
            seq: self.seq,
            time_us: now_us(),
        };
        self.seq += 1;
        let mut out = Vec::new();
        encode_datagram(&header, body, &mut out).unwrap();
        self.udp.send(&out).unwrap();
    }

    /// The datagrams that arrived since the last call.
    pub fn received(&self) -> Vec<Datagram> {
        let mut out = Vec::new();
        let mut buf = [0u8; 8193];
        while let Ok(n) = self.udp.recv(&mut buf) {
            if let Ok((_, body)) = decode_datagram(&buf[..n]) {
                out.push(body);
            }
        }
        out
    }
}
