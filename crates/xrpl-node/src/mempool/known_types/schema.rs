//! `StructuredData.cpp`: a schema is a row of type codes, and the data are the values behind one another in that order.

const MOST: usize = 256;
const DEEPEST: usize = 8;
const TRUTH: u8 = 0x01;
const LIST: u8 = 0x20;
const OPEN: u8 = 0x30;
const CLOSE: u8 = 0x31;

struct Cursor<'a>(&'a [u8], usize);

impl Cursor<'_> {
    fn next(&mut self) -> Option<u8> {
        let b = *self.0.get(self.1)?;
        self.1 += 1;
        Some(b)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.1 = self.1.checked_add(n).filter(|end| *end <= self.0.len())?;
        Some(())
    }
    /// The usual length before a value of any length.
    fn length(&mut self) -> Option<usize> {
        let mut byte = || self.next().map(usize::from);
        Some(match byte()? {
            n @ 0..=192 => n,
            n @ 193..=240 => 193 + (n - 193) * 256 + byte()?,
            n @ 241..=254 => 12_481 + (n - 241) * 65_536 + byte()? * 256 + byte()?,
            _ => return None,
        })
    }
}

fn width(code: u8) -> Option<usize> {
    Some(match code {
        TRUTH | 0x02 => 1,
        0x03 => 2,
        0x04 => 4,
        0x05 | 0x08 => 8,
        0x06 => 16,
        0x09..=0x0B => 20,
        0x07 | 0x0C => 32,
        0x0D => 33,
        _ => return None,
    })
}

/// One type off the schema, and its value off the data where there are any; whether it reads a byte of them.
fn one(schema: &mut Cursor<'_>, mut data: Option<&mut Cursor<'_>>, depth: usize) -> Option<bool> {
    let code = schema.next()?;
    if let Some(n) = width(code) {
        if let Some(d) = data {
            let first = d.0.get(d.1).copied();
            d.skip(n)?;
            if code == TRUTH && first > Some(1) {
                return None;
            }
        }
        return Some(true);
    }
    match code {
        // Text, bytes.
        0x0E | 0x0F => {
            if let Some(d) = data {
                let n = d.length()?;
                d.skip(n)?;
            }
            Some(true)
        }
        LIST if depth < DEEPEST => {
            let of = schema.1;
            // What reads nothing could be there 255 times for one byte.
            if !one(schema, None, depth + 1)? {
                return None;
            }
            if let Some(d) = data {
                for _ in 0..d.next()? {
                    one(&mut Cursor(schema.0, of), Some(&mut *d), depth + 1)?;
                }
            }
            Some(true)
        }
        OPEN if depth < DEEPEST => {
            let mut reads = false;
            loop {
                if *schema.0.get(schema.1)? == CLOSE {
                    schema.1 += 1;
                    return Some(reads);
                }
                reads |= one(schema, data.as_deref_mut(), depth + 1)?;
            }
        }
        _ => None,
    }
}

fn walk(schema: &[u8], mut data: Option<&mut Cursor<'_>>) -> bool {
    let mut s = Cursor(schema, 0);
    let fits = (1..=MOST).contains(&schema.len());
    while fits && s.1 < schema.len() {
        if one(&mut s, data.as_deref_mut(), 0).is_none() {
            return false;
        }
    }
    fits
}

/// `isWellFormedSchema`.
pub(super) fn well_formed(schema: &[u8]) -> bool {
    walk(schema, None)
}

/// `dataMatchesSchema`: to the last byte of both.
pub(super) fn describes(schema: &[u8], data: &[u8]) -> bool {
    let mut d = Cursor(data, 0);
    walk(schema, Some(&mut d)) && d.1 == data.len()
}
