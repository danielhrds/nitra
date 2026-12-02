//! What happened on one connection, for the log when it fails: which
//! datagrams went each way (by kind, RFC 7983's first-byte ranges), how far
//! ICE got, whether the encryption handshake (DTLS) finished, and what kinds
//! of addresses the other side offered. Counts and kinds only: an address
//! identifies the user's connection and is never kept here.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use str0m::IceConnectionState;

use crate::Route;

/// Datagrams of each kind in one direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    /// Connection checks (STUN binding requests).
    pub checks: u32,
    /// Answers to connection checks (STUN responses).
    pub answers: u32,
    /// Encryption handshake and keys (DTLS).
    pub dtls: u32,
    /// Video, audio and their feedback (RTP/RTCP).
    pub media: u32,
}

impl Traffic {
    /// Counts one datagram by its first bytes.
    pub fn count(&mut self, datagram: &[u8]) {
        let counter = match datagram {
            [0..=3, ..] => match datagram {
                // STUN: message class in bits 0x0110 of the type.
                [first, second, ..] => match u16::from_be_bytes([*first, *second]) & 0x0110 {
                    0x0000 => &mut self.checks,
                    0x0100 | 0x0110 => &mut self.answers,
                    _ => return, // an indication
                },
                _ => return,
            },
            [20..=63, ..] => &mut self.dtls,
            [128..=191, ..] => &mut self.media,
            _ => return,
        };
        *counter = counter.saturating_add(1);
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl fmt::Display for Traffic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} checks, {} check answers, {} DTLS, {} media",
            self.checks, self.answers, self.dtls, self.media
        )
    }
}

/// The kinds of addresses in the other side's offer or answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoteCandidates {
    pub local_network: u32,
    pub internet: u32,
    pub ipv6: u32,
    /// Of those, the public addresses learned from STUN (server reflexive).
    pub from_stun: u32,
}

impl RemoteCandidates {
    /// Reads the `a=candidate` lines of an SDP.
    pub fn from_sdp(sdp: &str) -> Self {
        let mut out = Self::default();
        for line in sdp.lines() {
            let Some(candidate) = line.trim().strip_prefix("a=candidate:") else {
                continue;
            };
            // foundation component protocol priority address port "typ" type
            let fields: Vec<&str> = candidate.split_whitespace().collect();
            let Some(ip) = fields.get(4).and_then(|a| a.parse::<IpAddr>().ok()) else {
                continue;
            };
            match Route::of(SocketAddr::new(ip, 0)) {
                Route::Lan => out.local_network += 1,
                Route::Internet => out.internet += 1,
                Route::Ipv6 => out.ipv6 += 1,
            }
            if fields.get(6) == Some(&"typ") && fields.get(7) == Some(&"srflx") {
                out.from_stun += 1;
            }
        }
        out
    }
}

impl fmt::Display for RemoteCandidates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} local network, {} internet ({} from STUN), {} IPv6",
            self.local_network, self.internet, self.from_stun, self.ipv6
        )
    }
}

/// One connection's diagnosis (see the module documentation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Diagnosis {
    pub sent: Traffic,
    pub received: Traffic,
    /// The last ICE state, if it ever changed.
    pub ice: Option<IceConnectionState>,
    /// ICE found a working path at some point.
    pub path_found: bool,
    /// The encryption handshake finished (str0m's `Connected`).
    pub secured: bool,
    pub remote: RemoteCandidates,
}

impl Diagnosis {
    pub fn ice_changed(&mut self, state: IceConnectionState) {
        self.ice = Some(state);
        if matches!(
            state,
            IceConnectionState::Connected | IceConnectionState::Completed
        ) {
            self.path_found = true;
        }
    }

    /// Where the connection stopped, in a sentence.
    pub fn verdict(&self) -> &'static str {
        if self.secured {
            "connected"
        } else if self.path_found {
            "a path works, but the encryption handshake (DTLS) did not finish"
        } else if self.received.is_empty() {
            "nothing arrived from the other PC"
        } else if self.received.answers == 0 {
            "the other PC's checks arrive, but ours get no answer (blocked on the way to the other PC, or its answers on the way back)"
        } else {
            "checks went both ways, but ICE found no working path"
        }
    }
}

impl fmt::Display for Diagnosis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}; ICE {:?}; sent {}; received {}; the other side offered {}",
            self.verdict(),
            self.ice,
            self.sent,
            self.received,
            self.remote
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datagrams_are_counted_by_kind() {
        let mut traffic = Traffic::default();
        traffic.count(&[0x00, 0x01, 0, 0]); // binding request
        traffic.count(&[0x01, 0x01, 0, 0]); // success response
        traffic.count(&[0x01, 0x11, 0, 0]); // error response
        traffic.count(&[0x00, 0x11, 0, 0]); // indication: not counted
        traffic.count(&[22, 0xfe, 0xfd]); // DTLS handshake
        traffic.count(&[0x80, 96]); // RTP
        traffic.count(&[0x90, 200]); // RTCP
        traffic.count(&[0x40]); // nothing we know
        traffic.count(&[]);
        assert_eq!(
            traffic,
            Traffic {
                checks: 1,
                answers: 2,
                dtls: 1,
                media: 2
            }
        );
    }

    #[test]
    fn remote_candidates_are_counted_by_kind() {
        let sdp = "v=0\r\n\
            a=candidate:h0 1 udp 2130706175 192.168.1.20 50000 typ host\r\n\
            a=candidate:h1 1 udp 2130706000 2001:db8::7 50001 typ host\r\n\
            a=candidate:s0 1 udp 1694498815 203.0.113.7 40000 typ srflx raddr 192.168.1.20 rport 50000\r\n\
            a=candidate:bad 1 udp 1 not-an-address 1 typ host\r\n";
        assert_eq!(
            RemoteCandidates::from_sdp(sdp),
            RemoteCandidates {
                local_network: 1,
                internet: 1,
                ipv6: 1,
                from_stun: 1
            }
        );
    }

    #[test]
    fn the_verdict_says_where_it_stopped() {
        let mut d = Diagnosis::default();
        assert_eq!(d.verdict(), "nothing arrived from the other PC");
        d.received.checks = 5;
        assert!(d.verdict().starts_with("the other PC's checks arrive"));
        d.received.answers = 1;
        assert!(d.verdict().starts_with("checks went both ways"));
        d.ice_changed(IceConnectionState::Checking);
        d.ice_changed(IceConnectionState::Connected);
        d.ice_changed(IceConnectionState::Disconnected);
        assert!(d.verdict().starts_with("a path works"));
        d.secured = true;
        assert_eq!(d.verdict(), "connected");
    }
}
