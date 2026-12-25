//! Which serial channel a phone's service is on: a minimal Service Discovery client.
//! Channel numbers are the phone's choice, so they have to be asked for.

use std::io::{self, Read, Write};

pub const HANDS_FREE_GATEWAY: u16 = 0x111f;
pub const MESSAGE_ACCESS_SERVER: u16 = 0x1132;

const RFCOMM: u64 = 0x0003;
const MAX_DEPTH: u8 = 8;

/// A data element: only what finding a channel needs.
#[derive(Debug, PartialEq)]
enum Element {
    Uint(u64),
    Uuid(u64),
    Seq(Vec<Element>),
    Other,
}

fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unreadable service record")
}

/// The RFCOMM channel of the first service with this id, if the phone offers one. `io` must
/// keep packet boundaries (a sequenced-packet socket): one read, one reply.
pub fn rfcomm_channel(io: &mut (impl Read + Write), service: u16) -> io::Result<Option<u8>> {
    let mut lists = vec![];
    let mut more = vec![];
    for id in 1..=32u16 {
        let [hi, lo] = service.to_be_bytes();
        // Services with this UUID; up to 1 KB per reply; attribute 4, the protocol list.
        let mut body = vec![0x35, 3, 0x19, hi, lo, 0x04, 0x00, 0x35, 3, 0x09, 0x00, 0x04];
        body.push(more.len() as u8);
        body.extend(&more);
        let mut packet = vec![0x06];
        packet.extend(id.to_be_bytes());
        packet.extend((body.len() as u16).to_be_bytes());
        packet.extend(body);
        io.write_all(&packet)?;

        let mut buf = [0; 4096];
        let n = io.read(&mut buf)?;
        let reply = &buf[..n];
        if n < 7 || reply[0] != 0x07 || reply[1..3] != id.to_be_bytes() {
            return Err(bad());
        }
        let len = u16::from_be_bytes([reply[5], reply[6]]) as usize;
        lists.extend(reply.get(7..7 + len).ok_or_else(bad)?);
        let rest = &reply[7 + len..];
        let more_len = *rest.first().ok_or_else(bad)? as usize;
        more = rest.get(1..1 + more_len).ok_or_else(bad)?.to_vec();
        if more.is_empty() {
            let (found, _) = element(&lists, 0).ok_or_else(bad)?;
            return Ok(channel_in(&found));
        }
    }
    Err(bad())
}

/// A protocol is listed as [RFCOMM, channel].
fn channel_in(e: &Element) -> Option<u8> {
    let Element::Seq(items) = e else { return None };
    if let [Element::Uuid(RFCOMM), Element::Uint(channel), ..] = items[..] {
        return u8::try_from(channel).ok().filter(|c| (1..=30).contains(c));
    }
    items.iter().find_map(channel_in)
}

fn element(b: &[u8], depth: u8) -> Option<(Element, &[u8])> {
    let (&head, rest) = b.split_first()?;
    let (kind, size) = (head >> 3, head & 7);
    let be = |b: &[u8]| b.iter().fold(0u64, |n, &x| n << 8 | x as u64);
    let (len, rest) = match size {
        0 if kind == 0 => (0, rest),
        0..=4 => (1 << size, rest),
        _ => {
            let width = 1 << (size - 5);
            (be(rest.get(..width)?) as usize, &rest[width..])
        }
    };
    let (data, rest) = (rest.get(..len)?, &rest[len..]);
    let e = match kind {
        1 if len <= 8 => Element::Uint(be(data)),
        // A long UUID holds the short one in its first four bytes.
        3 => Element::Uuid(be(data.get(..len.min(4))?)),
        6 | 7 if depth < MAX_DEPTH => {
            let (mut items, mut data) = (vec![], data);
            while !data.is_empty() {
                let (item, left) = element(data, depth + 1)?;
                items.push(item);
                data = left;
            }
            Element::Seq(items)
        }
        _ => Element::Other,
    };
    Some((e, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replies from a prepared list, one per request.
    struct Phone {
        replies: Vec<Vec<u8>>,
        asked: Vec<Vec<u8>>,
    }
    impl Write for Phone {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.asked.push(b.to_vec());
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Read for Phone {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let r = self.replies.remove(0);
            b[..r.len()].copy_from_slice(&r);
            Ok(r.len())
        }
    }

    fn reply(id: u8, part: &[u8], more: &[u8]) -> Vec<u8> {
        let mut r = vec![0x07, 0, id, 0, (part.len() + 3 + more.len()) as u8, 0, part.len() as u8];
        r.extend(part);
        r.push(more.len() as u8);
        r.extend(more);
        r
    }

    /// One service: attribute 4 = [[L2CAP], [RFCOMM, channel 8]].
    const LISTS: [u8; 21] = [
        0x35, 19, 0x35, 17, 0x09, 0x00, 0x04, 0x35, 12, 0x35, 3, 0x19, 0x01, 0x00, 0x35, 5, 0x19, 0x00,
        0x03, 0x08, 8,
    ];

    #[test]
    fn finds_the_channel_even_across_split_replies() {
        let mut phone = Phone {
            replies: vec![reply(1, &LISTS[..10], &[9, 9]), reply(2, &LISTS[10..], &[])],
            asked: vec![],
        };
        assert_eq!(rfcomm_channel(&mut phone, HANDS_FREE_GATEWAY).unwrap(), Some(8));
        assert!(phone.asked[0].ends_with(&[0x00, 0x04, 0]));
        assert!(phone.asked[1].ends_with(&[2, 9, 9]), "passes the continuation back");
    }

    #[test]
    fn no_service_is_none_and_junk_is_an_error() {
        let ask = |r: Vec<u8>| {
            rfcomm_channel(&mut Phone { replies: vec![r], asked: vec![] }, MESSAGE_ACCESS_SERVER)
        };
        assert_eq!(ask(reply(1, &[0x35, 0], &[])).unwrap(), None);
        assert!(ask(reply(1, &LISTS[..15], &[])).is_err());
        assert!(ask(vec![0x07, 0, 1]).is_err());
        assert!(ask(vec![0x01, 0, 1, 0, 2, 0, 3]).is_err());
        assert_eq!(element(&[0x35; 64], 0), None);
    }
}
