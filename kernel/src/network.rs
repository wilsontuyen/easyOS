//! One PCnet interface, DHCP lease acquisition and ARP response; no TCP/IP stack.
use crate::{
    netwire::{self, FRAME_SIZE},
    pcnet::Card,
};
use core::fmt::{self, Write};
use spin::Mutex;
use x86_64::structures::paging::OffsetPageTable;
struct State {
    card: Option<Card>,
    rx: [u8; FRAME_SIZE],
    tx: [u8; FRAME_SIZE],
    xid: u32,
    offered: Option<([u8; 4], [u8; 4])>,
    bound: Option<[u8; 4]>,
    lease: u32,
    ticks: u32,
    last_second: Option<u32>,
}
static STATE: Mutex<State> = Mutex::new(State {
    card: None,
    rx: [0; FRAME_SIZE],
    tx: [0; FRAME_SIZE],
    xid: 0,
    offered: None,
    bound: None,
    lease: 0,
    ticks: 0,
    last_second: None,
});
struct Text {
    bytes: [u8; 96],
    len: usize,
}
impl Write for Text {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.len + s.len() > 96 {
            return Err(fmt::Error);
        }
        self.bytes[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}
fn info(args: fmt::Arguments<'_>) {
    let mut text = Text {
        bytes: [0; 96],
        len: 0,
    };
    let _ = text.write_fmt(args);
    crate::log::log_info(core::str::from_utf8(&text.bytes[..text.len]).unwrap_or("Network event"));
}
pub fn init(mapper: &OffsetPageTable<'_>) {
    match Card::init(mapper) {
        Ok(Some(card)) => {
            let mut state = STATE.lock();
            let m = card.mac;
            let t = crate::rtc::now();
            state.xid = u32::from_be_bytes([m[2], m[3], m[4], m[5]])
                ^ ((t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32) << 8)
                ^ 0x45535901;
            state.card = Some(card);
            state.ticks = 4;
            info(format_args!(
                "PCnet ready MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                m[0], m[1], m[2], m[3], m[4], m[5]
            ));
        }
        Ok(None) => crate::log::log_info("Network: no AMD PCnet PCI adapter present"),
        Err(error) => crate::log::log_error(error),
    }
}
pub fn summary(out: &mut [u8; 48]) -> Option<(&str, bool)> {
    let state = STATE.lock();
    let card = state.card.as_ref()?;
    let mut text = Text {
        bytes: [0; 96],
        len: 0,
    };
    let bound = if let Some(ip) = state.bound {
        let _ = write!(
            text,
            "Net: {}.{}.{}.{} (PCnet)",
            ip[0], ip[1], ip[2], ip[3]
        );
        true
    } else {
        let _ = write!(
            text,
            "Net: PCnet {:02x}:{:02x}:{:02x} (DHCP...)",
            card.mac[3], card.mac[4], card.mac[5]
        );
        false
    };
    let len = text.len.min(out.len());
    out[..len].copy_from_slice(&text.bytes[..len]);
    core::str::from_utf8(&out[..len]).ok().map(|s| (s, bound))
}
pub fn poll(now: Option<crate::rtc::DateTime>) -> bool {
    let mut state = STATE.lock();
    let State {
        card,
        rx,
        tx,
        xid,
        offered,
        bound,
        lease,
        ticks,
        last_second,
    } = &mut *state;
    let Some(card) = card else {
        return false;
    };
    let mut changed = false;
    if let Some(t) = now {
        let second = t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32;
        let elapsed = match *last_second {
            None => 1,
            Some(prev) => ((second + 86400 - prev) % 86400).max(1),
        };
        *last_second = Some(second);
        *ticks = ticks.saturating_add(elapsed);
        if bound.is_some() {
            *lease = lease.saturating_sub(elapsed);
            if *lease == 0 {
                *bound = None;
                *offered = None;
                *ticks = 4;
                changed = true;
                crate::log::log_warn("Network DHCP lease expired; reacquiring");
            }
        }
    }
    // Fixed budget keeps a busy link from starving mouse/keyboard processing.
    for _ in 0..8 {
        let Some(n) = card.receive(rx) else {
            break;
        };
        if n == 0 {
            continue;
        }
        if let Some(reply) = netwire::dhcp_reply(&rx[..n], card.mac, *xid) {
            if reply.kind == 2 && bound.is_none() && offered.is_none() {
                *offered = Some((reply.ip, reply.server));
                *ticks = 4;
                crate::serial_println!(
                    "[NET] DHCP OFFER received rx={} tx={}",
                    card.received,
                    card.sent
                );
            } else if reply.kind == 5
                && *offered == Some((reply.ip, reply.server))
                && bound.is_none()
                && reply.lease > 0
            {
                *bound = Some(reply.ip);
                *lease = reply.lease.min(86400);
                changed = true;
                info(format_args!(
                    "Network DHCP bound {}.{}.{}.{}",
                    reply.ip[0], reply.ip[1], reply.ip[2], reply.ip[3]
                ));
                crate::serial_println!(
                    "[NET] DHCP ACK rx={} tx={} lease={}",
                    card.received,
                    card.sent,
                    reply.lease
                );
            } else if reply.kind == 6 && offered.is_some_and(|(_, server)| server == reply.server) {
                if bound.is_some() {
                    changed = true;
                }
                *bound = None;
                *offered = None;
                *ticks = 0;
                crate::log::log_warn("Network DHCP NAK; restarting discovery");
            }
        } else if let Some(ip) = *bound {
            if let Some(n) = netwire::arp_reply(&rx[..n], card.mac, ip, tx) {
                let _ = card.send(&tx[..n]);
            }
        }
    }
    if bound.is_none() && *ticks >= 4 {
        let n = netwire::dhcp_request(tx, card.mac, *xid, *offered);
        if card.send(&tx[..n]).is_ok() {
            *ticks = 0;
            crate::serial_println!(
                "[NET] DHCP {} queued tx={}",
                if offered.is_some() {
                    "REQUEST"
                } else {
                    "DISCOVER"
                },
                card.sent
            );
        }
    }
    changed
}
