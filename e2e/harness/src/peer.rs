//! What is on the other end of `--net socket=`.

use crate::temp::TempDir;
use anyhow::Result;
use e2e_protocol::echo;
use std::fmt;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::thread;

const MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
const ETHERNET: usize = 14;
const ARP: [u8; 2] = [0x08, 0x06];
const IPV4: [u8; 2] = [0x08, 0x00];
/// An IPv4 header without options, which no ping has.
const IP: usize = 20;
const ICMP: u8 = 1;

/// A host at `echo::ADDR` that answers ARP requests and pings.
///
/// It takes a frame a datagram, as gvproxy and vmnet-helper would, and
/// prints as its socket's path. It checks what the guest sends, for the VMM
/// promises no offloads here: a frame that is not whole gets no answer.
#[derive(Debug)]
pub struct Peer(TempDir);

impl Peer {
    pub fn new() -> Result<Self> {
        let peer = Self(TempDir::new()?);
        let socket = UnixDatagram::bind(peer.path())?;
        thread::spawn(move || {
            let mut frame = vec![0; 64 << 10];
            while let Ok((n, from)) = socket.recv_from(&mut frame) {
                // The VMM may start with a datagram that is no frame.
                if let (Some(reply), Some(to)) = (reply(&frame[..n]), from.as_pathname()) {
                    // Whether it came is for the guest to say.
                    drop(socket.send_to(&reply, to));
                }
            }
        });
        Ok(peer)
    }

    fn path(&self) -> PathBuf {
        self.0.0.join("net")
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.path().display().fmt(f)
    }
}

/// The answer to `frame`, if it asks for one.
fn reply(frame: &[u8]) -> Option<Vec<u8>> {
    let (header, packet) = frame.split_at_checked(ETHERNET)?;
    let kind = [header[12], header[13]];
    let body = match kind {
        ARP => arp(packet)?,
        IPV4 => ping(packet)?,
        _ => return None,
    };
    let mut reply = header[6..12].to_vec();
    reply.extend(MAC);
    reply.extend(kind);
    reply.extend(body);
    Some(reply)
}

/// "`ADDR` is at `MAC`", to who asks for `ADDR`.
fn arp(packet: &[u8]) -> Option<Vec<u8>> {
    const REQUEST: [u8; 8] = [0, 1, 0x08, 0, 6, 4, 0, 1];
    let packet = packet.get(..28)?;
    let us = echo::ADDR.ip().octets();
    if packet[..8] != REQUEST || packet[24..28] != us {
        return None;
    }
    let mut reply = REQUEST.to_vec();
    reply[7] = 2;
    reply.extend(MAC);
    reply.extend(us);
    reply.extend(&packet[8..18]);
    Some(reply)
}

/// The echo of an echo request to `ADDR`.
fn ping(packet: &[u8]) -> Option<Vec<u8>> {
    let len = usize::from(u16::from_be_bytes([*packet.get(2)?, packet[3]]));
    // A short frame is padded.
    let mut packet = packet.get(..len)?.to_vec();
    let (ip, icmp) = packet.split_at_mut_checked(IP)?;
    let whole = ip[0] == 0x45 && checksum(ip) == 0 && checksum(icmp) == 0;
    if !whole || ip[9] != ICMP || ip[16..20] != echo::ADDR.ip().octets() {
        return None;
    }
    if icmp.len() < 8 || icmp[..2] != [8, 0] {
        return None;
    }
    // Swapped addresses leave the header's checksum as it is.
    let (from, to) = ip[12..20].split_at_mut(4);
    from.swap_with_slice(to);
    icmp[0] = 0;
    icmp[2..4].fill(0);
    let sum = checksum(icmp);
    icmp[2..4].copy_from_slice(&sum.to_be_bytes());
    Some(packet)
}

/// RFC 1071's; 0 over data that holds its own.
fn checksum(data: &[u8]) -> u16 {
    let words = data
        .chunks(2)
        .map(|w| u32::from(u16::from_be_bytes([w[0], w.get(1).copied().unwrap_or(0)])));
    let mut sum: u32 = words.sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::{ARP, ETHERNET, IP, IPV4, MAC, Peer, checksum, reply};
    use crate::temp::TempDir;
    use e2e_protocol::echo;
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    const GUEST: [u8; 6] = [0x52, 0x54, 0, 1, 2, 3];

    fn frame(to: [u8; 6], kind: [u8; 2], body: &[u8]) -> Vec<u8> {
        [&to[..], &GUEST, &kind, body].concat()
    }

    fn echo_request(len: usize) -> Vec<u8> {
        let mut ip = vec![0x45, 0, 0, 0, 0, 7, 0x40, 0, 64, 1, 0, 0];
        ip[2..4].copy_from_slice(&((IP + len) as u16).to_be_bytes());
        ip.extend(echo::GUEST.octets());
        ip.extend(echo::ADDR.ip().octets());
        let sum = checksum(&ip);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
        let mut icmp = vec![0x5a; len];
        icmp[..8].copy_from_slice(&[8, 0, 0, 0, 1, 2, 0, 3]);
        let sum = checksum(&icmp);
        icmp[2..4].copy_from_slice(&sum.to_be_bytes());
        ip.extend(icmp);
        ip
    }

    #[test]
    fn answers_who_asks_for_its_address() {
        let mut ask = vec![0, 1, 8, 0, 6, 4, 0, 1];
        ask.extend(GUEST);
        ask.extend(echo::GUEST.octets());
        ask.extend([0; 6]);
        ask.extend(echo::ADDR.ip().octets());
        let answer = reply(&frame([0xff; 6], ARP, &ask)).unwrap();
        assert_eq!(answer[..6], GUEST);
        let mut want = vec![0, 1, 8, 0, 6, 4, 0, 2];
        want.extend(MAC);
        want.extend(echo::ADDR.ip().octets());
        want.extend(GUEST);
        want.extend(echo::GUEST.octets());
        assert_eq!(answer[ETHERNET..], want);

        // Another's address.
        *ask.last_mut().unwrap() += 1;
        assert_eq!(reply(&frame([0xff; 6], ARP, &ask)), None);
    }

    #[test]
    fn echoes_a_ping() {
        // An odd length too, and one that Ethernet pads.
        for len in [8, 64, 209, 1480] {
            let ask = echo_request(len);
            let mut sent = frame(MAC, IPV4, &ask);
            sent.resize(sent.len().max(60), 0);
            let answer = reply(&sent).unwrap();
            let (ip, icmp) = answer[ETHERNET..].split_at(IP);
            assert_eq!(ip[12..16], echo::ADDR.ip().octets());
            assert_eq!(ip[16..20], echo::GUEST.octets());
            assert_eq!((checksum(ip), checksum(icmp)), (0, 0));
            assert_eq!(icmp[..2], [0, 0]);
            assert_eq!(icmp[4..], ask[IP + 4..]);
        }
    }

    #[test]
    fn serves_a_socket_connected_to_it() {
        let dir = TempDir::new().unwrap();
        let peer = Peer::new().unwrap();
        let socket = UnixDatagram::bind(dir.0.join("vmm")).unwrap();
        socket.connect(peer.path()).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        socket.send(b"VFKT").unwrap();
        let ask = frame(MAC, IPV4, &echo_request(1480));
        assert_eq!(socket.send(&ask).unwrap(), ask.len());
        let mut answer = vec![0; 2048];
        let n = socket.recv(&mut answer).unwrap();
        assert_eq!(Some(&answer[..n]), reply(&ask).as_deref());
    }

    #[test]
    fn drops_what_is_not_whole() {
        let mut ask = echo_request(64);
        *ask.last_mut().unwrap() ^= 1;
        assert_eq!(reply(&frame(MAC, IPV4, &ask)), None);
        let short = &echo_request(64)[..40];
        assert_eq!(reply(&frame(MAC, IPV4, short)), None);
        assert_eq!(reply(b"VFKT"), None);
    }
}
