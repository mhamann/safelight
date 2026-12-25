//! What the beginning of a photo's file tells: enough to recognize the file and to show
//! a small picture of it, without reading the rest (tens of megabytes, from a camera or
//! a card that may be slow).

/// Bytes read from the start of a file to look at it. Cameras put the shooting data and
/// a thumbnail there. A file is recognized by its size and the hash of these.
pub const HEAD: u64 = 256 << 10;

/// Thumbnails bigger than this aren't worth reading for a small picture.
const MAX_LEN: u64 = 4 << 20;
/// Smaller ones are broken (or not pictures).
const MIN_LEN: u64 = 500;

/// A JPEG inside a photo's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thumbnail {
    /// Where it is in the file (perhaps past the part looked at).
    pub start: u64,
    pub len: u64,
    /// EXIF orientation (1–8) to show it with.
    pub orientation: u16,
}

impl Thumbnail {
    /// Its bytes, if `head` (the file's start) has them all.
    pub fn within<'a>(&self, head: &'a [u8]) -> Option<&'a [u8]> {
        let start = usize::try_from(self.start).ok()?;
        head.get(start..start.checked_add(usize::try_from(self.len).ok()?)?)
    }
}

/// The smallest JPEG inside the photo whose file starts with `head`: raws (CR2, CR3,
/// NEF, ARW, DNG, RAF, ORF, RW2...) and JPEGs carry one for the camera's screen.
pub fn thumbnail(head: &[u8]) -> Option<Thumbnail> {
    if head.starts_with(&[0xff, 0xd8]) {
        return in_jpeg(head, 0);
    }
    if head.starts_with(b"FUJIFILM") {
        let start = be32(head, 84)? as u64;
        let len = be32(head, 88)? as u64;
        let whole = Thumbnail {
            start,
            len,
            orientation: 1,
        };
        return in_jpeg(head, start as usize).or(plausible(whole).then_some(whole));
    }
    if head.get(4..8) == Some(b"ftyp") {
        return in_cr3(head);
    }
    Tiff::at(head, 0)?.thumbnail()
}

/// `jpeg` saying it's to be shown with `orientation` (a raw's thumbnail doesn't: the raw
/// around it does).
pub fn oriented(jpeg: &[u8], orientation: u16) -> Vec<u8> {
    if orientation <= 1 || !jpeg.starts_with(&[0xff, 0xd8]) {
        return jpeg.to_vec();
    }
    let mut out = vec![0xff, 0xd8, 0xff, 0xe1, 0, 34];
    // One IFD with one entry: tag 0x112, a SHORT.
    out.extend(b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01");
    out.extend(orientation.to_be_bytes());
    out.extend([0; 6]);
    out.extend(&jpeg[2..]);
    out
}

fn plausible(t: Thumbnail) -> bool {
    (MIN_LEN..=MAX_LEN).contains(&t.len)
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn find(b: &[u8], what: &[u8]) -> Option<usize> {
    b.windows(what.len()).position(|w| w == what)
}

/// The EXIF thumbnail of the JPEG at `start`.
fn in_jpeg(head: &[u8], start: usize) -> Option<Thumbnail> {
    let mut at = start.checked_add(2)?;
    loop {
        let marker = be16(head, at)?;
        // (Metadata comes before the picture itself.)
        if !(0xffc0..=0xfffe).contains(&marker) || marker == 0xffda {
            return None;
        }
        let len = be16(head, at + 2)? as usize;
        if marker == 0xffe1 && head.get(at + 4..at + 10) == Some(b"Exif\0\0") {
            return Tiff::at(head, at + 10)?.thumbnail();
        }
        at += 2 + len;
    }
}

/// CR3 (an MP4-like file): Canon's `THMB` box; the orientation is in `CMT1`.
fn in_cr3(head: &[u8]) -> Option<Thumbnail> {
    let thmb = find(head, b"THMB")?;
    let len = be32(head, thmb + 12)? as u64;
    let start = thmb + 16 + find(head.get(thmb + 16..thmb + 48)?, &[0xff, 0xd8, 0xff])?;
    let orientation = find(head, b"CMT1")
        .and_then(|at| Tiff::at(head, at + 4))
        .and_then(|t| t.orientation())
        .unwrap_or(1);
    let t = Thumbnail {
        start: start as u64,
        len,
        orientation,
    };
    plausible(t).then_some(t)
}

/// A TIFF structure: what raws are, and what EXIF is.
struct Tiff<'a> {
    file: &'a [u8],
    /// Where it starts (its offsets count from here).
    base: usize,
    little: bool,
}

struct Ifd {
    /// (tag, type, count, where its value is).
    entries: Vec<(u16, u16, u32, usize)>,
    next: u32,
}

impl<'a> Tiff<'a> {
    fn at(file: &'a [u8], base: usize) -> Option<Self> {
        let little = match file.get(base..base.checked_add(2)?)? {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        Some(Self { file, base, little })
    }

    fn u16(&self, at: usize) -> Option<u16> {
        let v = be16(self.file, at)?;
        Some(if self.little { v.swap_bytes() } else { v })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let v = be32(self.file, at)?;
        Some(if self.little { v.swap_bytes() } else { v })
    }

    fn ifd(&self, offset: u32) -> Option<Ifd> {
        let at = self.base.checked_add(offset as usize)?;
        let n = self.u16(at)?.min(512) as usize;
        let entries = (0..n)
            .map_while(|i| {
                let e = at + 2 + 12 * i;
                let (tag, kind, count) = (self.u16(e)?, self.u16(e + 2)?, self.u32(e + 4)?);
                let bytes = match kind {
                    3 => 2,
                    4 | 13 => 4,
                    _ => 1,
                } * count as u64;
                let value = if bytes <= 4 {
                    e + 8
                } else {
                    self.base.checked_add(self.u32(e + 8)? as usize)?
                };
                Some((tag, kind, count, value))
            })
            .collect();
        Some(Ifd {
            entries,
            next: self.u32(at + 2 + 12 * n).unwrap_or(0),
        })
    }

    /// The numbers of `tag` in `ifd` (at most a few).
    fn numbers(&self, ifd: &Ifd, tag: u16) -> Vec<u32> {
        let Some(&(_, kind, count, at)) = ifd.entries.iter().find(|e| e.0 == tag) else {
            return Vec::new();
        };
        (0..count.min(8) as usize)
            .map_while(|i| match kind {
                3 => self.u16(at + 2 * i).map(u32::from),
                4 | 13 => self.u32(at + 4 * i),
                _ => None,
            })
            .collect()
    }

    fn number(&self, ifd: &Ifd, tag: u16) -> Option<u32> {
        match self.numbers(ifd, tag)[..] {
            [n] => Some(n),
            _ => None,
        }
    }

    fn first(&self) -> Option<Ifd> {
        self.ifd(self.u32(self.base + 4)?)
    }

    fn orientation(&self) -> Option<u16> {
        let o = self.number(&self.first()?, 0x112)?;
        (1..=8).contains(&o).then_some(o as u16)
    }

    fn thumbnail(&self) -> Option<Thumbnail> {
        let orientation = self.orientation().unwrap_or(1);
        let mut waiting = vec![self.u32(self.base + 4)?];
        let mut seen = Vec::new();
        let mut best: Option<Thumbnail> = None;
        while let Some(offset) = waiting.pop() {
            if offset == 0 || seen.contains(&offset) || seen.len() > 16 {
                continue;
            }
            seen.push(offset);
            let Some(ifd) = self.ifd(offset) else {
                continue;
            };
            waiting.push(ifd.next);
            waiting.extend(self.numbers(&ifd, 0x14a));
            // Panasonic: the whole JPEG, with a thumbnail of its own.
            if let Some(&(_, _, _, at)) = ifd.entries.iter().find(|e| e.0 == 0x2e)
                && let Some(t) = in_jpeg(self.file, at)
            {
                return Some(Thumbnail { orientation, ..t });
            }
            let jpeg = self
                .number(&ifd, 0x201)
                .zip(self.number(&ifd, 0x202))
                .or_else(|| {
                    // (6 and 7: JPEG. The raw data itself may say so too, but is far
                    // too big.)
                    matches!(self.number(&ifd, 0x103), Some(6 | 7))
                        .then(|| self.number(&ifd, 0x111).zip(self.number(&ifd, 0x117)))
                        .flatten()
                });
            let Some((start, len)) = jpeg else { continue };
            let t = Thumbnail {
                start: self.base as u64 + start as u64,
                len: len as u64,
                orientation,
            };
            // Its first bytes, where they can be seen, must be a JPEG's.
            let looks_wrong = usize::try_from(t.start)
                .ok()
                .and_then(|s| self.file.get(s..s + 2))
                .is_some_and(|b| b != [0xff, 0xd8]);
            if plausible(t) && !looks_wrong && best.is_none_or(|b| t.len < b.len) {
                best = Some(t);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TIFF with an orientation in its first IFD and, in the second, a JPEG of `len`
    /// bytes; `little`-endian or not.
    fn tiff(little: bool, orientation: u16, len: usize) -> Vec<u8> {
        let w16 = |v: u16| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let w32 = |v: u32| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let mut out = if little {
            b"II".to_vec()
        } else {
            b"MM".to_vec()
        };
        out.extend(w16(42));
        out.extend(w32(8));
        out.extend(w16(1));
        out.extend(w16(0x112));
        out.extend(w16(3));
        out.extend(w32(1));
        out.extend(w16(orientation));
        out.extend(w16(0));
        out.extend(w32(26));
        assert_eq!(out.len(), 26);
        out.extend(w16(2));
        for (tag, v) in [(0x201, 56), (0x202, len as u32)] {
            out.extend(w16(tag));
            out.extend(w16(4));
            out.extend(w32(1));
            out.extend(w32(v));
        }
        out.extend(w32(0));
        assert_eq!(out.len(), 56);
        out.extend([0xff, 0xd8, 0xff]);
        out.resize(56 + len, 7);
        out
    }

    #[test]
    fn finds_a_raws_thumbnail() {
        for little in [true, false] {
            let file = tiff(little, 6, 2000);
            let t = thumbnail(&file).unwrap();
            assert_eq!((t.start, t.len, t.orientation), (56, 2000, 6));
            assert_eq!(t.within(&file).unwrap()[..2], [0xff, 0xd8]);
            // Past what was read: still known where.
            let t = thumbnail(&file[..500]).unwrap();
            assert_eq!((t.start, t.within(&file[..500])), (56, None));
        }
    }

    #[test]
    fn finds_a_jpegs_exif_thumbnail() {
        let exif = tiff(false, 3, 1500);
        let mut file = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xe1];
        file.extend((exif.len() as u16 + 8).to_be_bytes());
        file.extend(b"Exif\0\0");
        let base = file.len() as u64;
        file.extend(&exif);
        file.extend([0xff, 0xda, 0, 2]);
        let t = thumbnail(&file).unwrap();
        assert_eq!((t.start, t.len, t.orientation), (base + 56, 1500, 3));

        // The same JPEG inside a RAF.
        let mut raf = b"FUJIFILMCCD-RAW ".to_vec();
        raf.resize(148, 0);
        raf[84..88].copy_from_slice(&148u32.to_be_bytes());
        raf[88..92].copy_from_slice(&(file.len() as u32).to_be_bytes());
        raf.extend(&file);
        assert_eq!(thumbnail(&raf).unwrap().start, 148 + base + 56);
    }

    #[test]
    fn finds_a_cr3s_thumbnail() {
        let mut file = b"\0\0\0\x18ftypcrx \0\0\0\x01crx isom".to_vec();
        file.extend(b"\0\0\0\0CMT1");
        file.extend(tiff(true, 8, 600));
        file.extend(b"\0\0\0\0THMB\0\0\0\0\0\xa0\0\x78\0\0\x03\xe8\0\x01\0\0");
        let start = file.len() as u64;
        file.extend([0xff, 0xd8, 0xff]);
        file.resize(start as usize + 1000, 1);
        let t = thumbnail(&file).unwrap();
        assert_eq!((t.start, t.len, t.orientation), (start, 1000, 8));
    }

    #[test]
    fn thumbnails_can_say_which_way_up_they_go() {
        let jpeg = [0xff, 0xd8, 0xff, 0xdb, 0, 2, 0xff, 0xda];
        assert_eq!(oriented(&jpeg, 1), jpeg);
        let turned = oriented(&jpeg, 6);
        assert_eq!(turned[2..4], [0xff, 0xe1]);
        // The segment ends where the next begins, and reads as it should.
        let len = u16::from_be_bytes([turned[4], turned[5]]) as usize;
        assert_eq!(turned[4 + len..], jpeg[2..]);
        assert_eq!(Tiff::at(&turned, 12).unwrap().orientation(), Some(6));
    }

    #[test]
    fn nonsense_has_none() {
        let good = tiff(true, 1, 900);
        for bad in [
            &b""[..],
            b"II",
            b"\xff\xd8",
            b"hello there, this is text",
            &good[..30],
        ] {
            assert_eq!(thumbnail(bad), None);
        }
        // Every way of cutting or damaging it is survived.
        for i in 0..good.len().min(80) {
            for v in [0, 0x7f, 0xff] {
                let mut b = good.clone();
                b[i] = v;
                let _ = thumbnail(&b);
                let _ = thumbnail(&b[..i]);
            }
        }
    }
}
