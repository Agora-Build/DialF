//! Wraps the phone's own H.264 in fragmented MP4, which browsers play through Media Source
//! Extensions over plain HTTP. Nothing is re-encoded.

fn boxed(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let len: usize = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = (len as u32).to_be_bytes().to_vec();
    out.extend(kind);
    parts.iter().for_each(|p| out.extend(*p));
    out
}

fn full(kind: &[u8; 4], version: u8, flags: u32, parts: &[&[u8]]) -> Vec<u8> {
    let head = ((version as u32) << 24 | flags).to_be_bytes();
    let mut all: Vec<&[u8]> = vec![&head];
    all.extend(parts);
    boxed(kind, &all)
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|n| n.to_be_bytes()).collect()
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
const TIMESCALE: u32 = 1_000_000;

/// The header a player needs before the first frame.
pub fn init(width: u16, height: u16, avcc: &[u8]) -> Vec<u8> {
    let (w, h) = (width as u32, height as u32);
    let size = [width.to_be_bytes(), height.to_be_bytes()].concat();
    let entry = boxed(
        b"avc1",
        &[
            &[0; 6], &[0, 1], &[0; 16], &size, &u32s(&[0x48_0000, 0x48_0000]), &[0; 4], &[0, 1], &[0; 32],
            &[0, 24, 0xff, 0xff], &boxed(b"avcC", &[avcc]),
        ],
    );
    let stbl = boxed(
        b"stbl",
        &[
            &full(b"stsd", 0, 0, &[&u32s(&[1]), &entry]),
            &full(b"stts", 0, 0, &[&[0; 4]]),
            &full(b"stsc", 0, 0, &[&[0; 4]]),
            &full(b"stsz", 0, 0, &[&[0; 8]]),
            &full(b"stco", 0, 0, &[&[0; 4]]),
        ],
    );
    let dref = full(b"dref", 0, 0, &[&u32s(&[1]), &full(b"url ", 0, 1, &[])]);
    let minf = boxed(b"minf", &[&full(b"vmhd", 0, 1, &[&[0; 8]]), &boxed(b"dinf", &[&dref]), &stbl]);
    let mdia = boxed(
        b"mdia",
        &[
            &full(b"mdhd", 0, 0, &[&u32s(&[0, 0, TIMESCALE, 0]), &[0x55, 0xc4, 0, 0]]),
            &full(b"hdlr", 0, 0, &[&[0; 4], b"vide", &[0; 12], b"v\0"]),
            &minf,
        ],
    );
    let tkhd = full(b"tkhd", 0, 7, &[&u32s(&[0, 0, 1, 0, 0]), &[0; 16], &u32s(&MATRIX), &u32s(&[w << 16, h << 16])]);
    let mvhd = full(
        b"mvhd",
        0,
        0,
        &[&u32s(&[0, 0, TIMESCALE, 0, 0x10000]), &[1, 0], &[0; 10], &u32s(&MATRIX), &[0; 24], &u32s(&[2])],
    );
    let mvex = boxed(b"mvex", &[&full(b"trex", 0, 0, &[&u32s(&[1, 1, 0, 0, 0])])]);
    let ftyp = boxed(b"ftyp", &[b"iso5", &u32s(&[512]), b"iso5iso6avc1mp41"]);
    [ftyp, boxed(b"moov", &[&mvhd, &boxed(b"trak", &[&tkhd, &mdia]), &mvex])].concat()
}

/// One frame. `start` and `duration` are in microseconds.
pub fn frame(sequence: u32, start: u64, duration: u32, key: bool, data: &[u8]) -> Vec<u8> {
    let flags = if key { 0x200_0000 } else { 0x101_0000 };
    let moof = |offset: u32| {
        let traf = boxed(
            b"traf",
            &[
                &full(b"tfhd", 0, 0x20000, &[&u32s(&[1])]),
                &full(b"tfdt", 1, 0, &[&start.to_be_bytes()]),
                &full(b"trun", 0, 0x701, &[&u32s(&[1, offset, duration, data.len() as u32, flags])]),
            ],
        );
        boxed(b"moof", &[&full(b"mfhd", 0, 0, &[&u32s(&[sequence])]), &traf])
    };
    let offset = moof(0).len() as u32 + 8;
    [moof(offset), boxed(b"mdat", &[data])].concat()
}

/// Bits of an SPS, most significant first.
struct Bits {
    bits: Vec<bool>,
    at: usize,
}

impl Bits {
    fn u(&mut self, n: usize) -> Option<u32> {
        let v = self.bits.get(self.at..self.at + n)?.iter().fold(0, |v, &b| v << 1 | b as u32);
        self.at += n;
        Some(v)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.u(1)? == 1)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1) as u32 + self.u(zeros)?)
    }
}

fn put_ue(out: &mut Vec<bool>, v: u32) {
    let v = v + 1;
    let len = 32 - v.leading_zeros();
    out.extend((1..len).map(|_| false));
    out.extend((0..len).rev().map(|i| v >> i & 1 == 1));
}

/// Make an avcC say that frames are never reordered. The phone's doesn't, and browsers then
/// hold back up to 14 frames (~240 ms) in case some are. `None` if it can't be read.
pub fn low_delay(avcc: &[u8]) -> Option<Vec<u8>> {
    if avcc.get(5)? & 31 != 1 {
        return None;
    }
    let len = u16::from_be_bytes([*avcc.get(6)?, *avcc.get(7)?]) as usize;
    let sps = low_delay_sps(avcc.get(8..8 + len)?)?;
    let mut out = avcc[..6].to_vec();
    out.extend((sps.len() as u16).to_be_bytes());
    out.extend(sps);
    out.extend(&avcc[8 + len..]);
    Some(out)
}

fn low_delay_sps(sps: &[u8]) -> Option<Vec<u8>> {
    // Drop the 3 inserted after every two zeros.
    let (mut raw, mut zeros) = (vec![], 0);
    for &x in sps.get(1..)? {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue;
        }
        raw.push(x);
        zeros = if x == 0 { zeros + 1 } else { 0 };
    }
    let bits = raw.iter().flat_map(|b| (0..8).rev().map(move |i| b >> i & 1 == 1)).collect();
    let mut b = Bits { bits, at: 0 };
    let profile = b.u(8)?;
    b.u(16)?;
    b.ue()?;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128].contains(&profile) {
        if b.ue()? == 3 {
            b.u(1)?;
        }
        b.ue()?;
        b.ue()?;
        b.u(1)?;
        if b.flag()? {
            return None; // scaling lists
        }
    }
    b.ue()?;
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => return None,
        _ => {}
    }
    let refs = b.ue()?;
    b.u(1)?;
    b.ue()?;
    b.ue()?;
    if !b.flag()? {
        b.u(1)?;
    }
    b.u(1)?;
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    let vui_at = b.at;
    let mut out;
    if b.flag()? {
        if b.flag()? && b.u(8)? == 255 {
            b.u(32)?;
        }
        if b.flag()? {
            b.u(1)?;
        }
        if b.flag()? {
            b.u(4)?;
            if b.flag()? {
                b.u(24)?;
            }
        }
        if b.flag()? {
            b.ue()?;
            b.ue()?;
        }
        if b.flag()? {
            b.u(32)?;
            b.u(33)?;
        }
        let mut hrd = false;
        for _ in 0..2 {
            if b.flag()? {
                hrd = true;
                let n = b.ue()?;
                b.u(8)?;
                for _ in 0..=n {
                    b.ue()?;
                    b.ue()?;
                    b.u(1)?;
                }
                b.u(20)?;
            }
        }
        if hrd {
            b.u(1)?;
        }
        b.u(1)?;
        let restriction_at = b.at;
        if b.flag()? {
            b.u(1)?;
            for _ in 0..4 {
                b.ue()?;
            }
            if b.ue()? == 0 && b.ue()? <= refs.max(1) {
                return Some(sps.to_vec()); // already says so
            }
        }
        out = b.bits[..restriction_at].to_vec();
    } else {
        out = b.bits[..vui_at].to_vec();
        out.push(true);
        out.extend([false; 8]);
    }
    out.extend([true, true]);
    for v in [0, 0, 16, 16, 0, refs.max(1)] {
        put_ue(&mut out, v);
    }
    out.push(true);
    out.resize(out.len().next_multiple_of(8), false);

    let mut done = vec![sps[0]];
    let mut zeros = 0;
    for byte in out.chunks(8).map(|c| c.iter().fold(0u8, |v, &b| v << 1 | b as u8)) {
        if zeros >= 2 && byte <= 3 {
            done.push(3);
            zeros = 0;
        }
        done.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    Some(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// High profile, 1 reference, no VUI: hand-built.
    fn sps(vui: bool) -> Vec<u8> {
        let mut b: Vec<bool> = vec![];
        for byte in [100u8, 0, 40] {
            b.extend((0..8).rev().map(|i| byte >> i & 1 == 1));
        }
        for v in [0, 1, 0, 0] {
            put_ue(&mut b, v);
        }
        b.extend([false, false]);
        put_ue(&mut b, 0);
        put_ue(&mut b, 2);
        put_ue(&mut b, 1);
        b.push(false);
        put_ue(&mut b, 74);
        put_ue(&mut b, 163);
        b.extend([true, true, false, vui]);
        if vui {
            b.extend([false; 9]);
        }
        b.push(true);
        b.resize(b.len().next_multiple_of(8), false);
        let mut out = vec![0x67];
        out.extend(b.chunks(8).map(|c| c.iter().fold(0u8, |v, &x| v << 1 | x as u8)));
        out
    }

    #[test]
    fn declares_no_reordering_once() {
        for vui in [false, true] {
            let fixed = low_delay_sps(&sps(vui)).unwrap();
            assert_ne!(fixed, sps(vui));
            assert_eq!(low_delay_sps(&fixed).unwrap(), fixed, "already right: left alone");
        }
        assert_eq!(low_delay_sps(&[0x67, 100]), None);
        assert_eq!(low_delay(&[1, 2, 3]), None);
        let s = sps(false);
        let avcc = [&[1, 100, 0, 40, 255, 0xe1, 0, s.len() as u8][..], &s, &[1, 0, 1, 0x68]].concat();
        let fixed = low_delay(&avcc).unwrap();
        assert!(fixed.ends_with(&[1, 0, 1, 0x68]));
        assert_eq!(fixed[7] as usize, fixed.len() - 12);
    }

    #[test]
    fn boxes_add_up() {
        let walk = |mut b: &[u8]| {
            let mut kinds = vec![];
            while !b.is_empty() {
                let n = u32::from_be_bytes(b[..4].try_into().unwrap()) as usize;
                kinds.push(String::from_utf8(b[4..8].to_vec()).unwrap());
                b = &b[n..];
            }
            kinds
        };
        assert_eq!(walk(&init(1206, 2622, &[1, 2, 3])), ["ftyp", "moov"]);
        let f = frame(1, 5, 16667, true, b"DATA");
        assert_eq!(walk(&f), ["moof", "mdat"]);
        // The frame's data is where the header says it is.
        let trun = f.windows(4).position(|w| w == b"trun").unwrap();
        let offset = u32::from_be_bytes(f[trun + 12..trun + 16].try_into().unwrap()) as usize;
        assert_eq!(&f[offset..], b"DATA");
    }
}
