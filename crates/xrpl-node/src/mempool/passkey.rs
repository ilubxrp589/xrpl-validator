//! Feature `pq`, AlphaNet's profile: P-256 keys and passkey (WebAuthn) signatures, as XRPLF xrpld `5f17c293ab`
//! ("5f17c29", AlphaNet's code) verifies and gates them. The rules and their citations are in
//! `docs/post-quantum/passkey-2026-12-14.md`; in short:
//!
//! - A P-256 key is 65 bytes, `F6 ‖ x ‖ y` (`PublicKey.h:60`; `publicKeyType`, `PublicKey.cpp:305-306`, the shape
//!   only). Its plain signature is a strict DER `(r, s)` with a low `s`, ECDSA over SHA-256 of the message, by a point
//!   on the curve ([`verify_p256`]; `verify`, `PublicKey.cpp:594-606`).
//! - A passkey signature is a `PasskeySignature` object (`PasskeyID`, `AuthenticatorData`, `ClientDataJSON`,
//!   `Signature`) beside a P-256 `SigningPubKey`: its `clientDataJSON` read by xrpld's `json::Reader` ([`json`]) must
//!   be an object with `type` "webauthn.get" and a string `challenge` whose base64url decoding ([`base64url_decode`])
//!   is the whole signing data; the signature is then a plain P-256 signature over `authenticatorData ‖
//!   SHA-256(clientDataJSON)` ([`verify_passkey`]; `verifyPasskeySignature`, `STTx.cpp:676-722`).
//! - Only a transaction may carry one (`TxFormats.cpp:33`): the templates of `Signer`, `BatchSigner`,
//!   `CounterpartySignature` and `SponsorSignature` do not list it, so xrpld cannot even build such a transaction
//!   ([`structure`]).
//! - A P-256 signature is verified whatever the rules; `preflightCheckPasskey` then refuses a P-256 key or a
//!   `PasskeySignature` while Passkey is off (`temDISABLED`), and a misplaced `PasskeySignature` (`temMALFORMED`)
//!   ([`check_passkey`]; `Transactor.cpp:189-227`).
//! - `PasskeyListSet` (type 201) needs Passkey; its preflight is [`list_set_preflight`] (`SetPasskeyList.cpp:30-79`).
//!
//! OpenSSL verifies, as in xrpld (`verifyP256ECDSA`, `PublicKey.cpp:528-565`), through the `openssl` crate the engine
//! already links: no new crate. Nothing here exists without feature `pq`, and nothing applies under the `xrplf/quantum`
//! profile, whose key table has no P-256 row.

use sha2::{Digest, Sha256};

use super::context::amendment_enabled;
use super::preflight::Refusal;
use super::stobject::{get, inner, Field};
use super::ter;

/// `PasskeySignature`, OBJECT 254, not signing (`sfields.macro:456`).
pub(crate) const PASSKEY_SIGNATURE: (u8, u8) = (14, 254);
/// `Passkeys`, ARRAY 254 (`sfields.macro:458`).
const PASSKEYS: (u8, u8) = (15, 254);
/// `PasskeyID`, `AuthenticatorData`, `ClientDataJSON`: VL 254, 253, 252 (`sfields.macro:453-455`).
const PASSKEY_ID: (u8, u8) = (7, 254);
const AUTHENTICATOR_DATA: (u8, u8) = (7, 253);
const CLIENT_DATA_JSON: (u8, u8) = (7, 252);
/// `Signature` (VL 6), `PublicKey` (VL 1), `SigningPubKey` (VL 3), `TxnSignature` (VL 4), `Signers` (ARRAY 3).
const SIGNATURE: (u8, u8) = (7, 6);
const PUBLIC_KEY: (u8, u8) = (7, 1);
const SIGNING_PUB_KEY: (u8, u8) = (7, 3);
const TXN_SIGNATURE: (u8, u8) = (7, 4);
const SIGNERS: (u8, u8) = (15, 3);
/// `PasskeyListSet`'s transaction type (`transactions.macro:1391`).
pub(crate) const TT_PASSKEY_LIST_SET: u16 = 201;

/// Whether the rules here apply: AlphaNet's profile.
pub(crate) fn applies() -> bool {
    crate::pq::profile() == crate::pq::Profile::AlphaNet
}

/// A P-256 key as `publicKeyType` reads it, on AlphaNet's profile: 65 bytes, the first `F6`.
pub(crate) fn is_p256_key(key: &[u8]) -> bool {
    applies() && key.len() == 65 && key[0] == 0xF6
}

fn field<'a>(obj: &[Field<'a>], f: (u8, u8)) -> Option<&'a [u8]> {
    get(obj, f.0, f.1).map(|x| x.value)
}

// ---- R1: a plain P-256 signature ------------------------------------------------------------------------------------

/// Half the P-256 group order, `(n - 1) / 2`, big-endian: a low-S signature has `s` at most this
/// (`kP256HalfOrder`, `PublicKey.cpp:491-495`).
const HALF_ORDER: [u8; 32] = [
    0x7F, 0xFF, 0xFF, 0xFF, 0x80, 0x00, 0x00, 0x00, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xDE, 0x73, 0x7D,
    0x56, 0xD3, 0x8B, 0xCF, 0x42, 0x79, 0xDC, 0xE5, 0x61, 0x7E, 0x31, 0x92, 0xA8,
];

/// `sigPart` (`PublicKey.cpp:120-144`): `02 len value`, 1 to 33 bytes, not negative, not zero, not padded.
fn sig_part<'a>(buf: &mut &'a [u8]) -> Option<&'a [u8]> {
    if buf.len() < 3 || buf[0] != 0x02 {
        return None;
    }
    let len = usize::from(buf[1]);
    *buf = &buf[2..];
    if len > buf.len() || len < 1 || len > 33 {
        return None;
    }
    if buf[0] & 0x80 != 0 {
        return None;
    }
    if buf[0] == 0 && (len == 1 || buf[1] & 0x80 == 0) {
        return None;
    }
    let number = &buf[..len];
    *buf = &buf[len..];
    Some(number)
}

/// `copyInteger` (`PublicKey.cpp:498-509`): right-aligned in 32 bytes, a leading zero dropped; wider fails.
fn copy_integer(mut integer: &[u8]) -> Option<[u8; 32]> {
    if integer[0] == 0 {
        integer = &integer[1..];
    }
    if integer.len() > 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out[32 - integer.len()..].copy_from_slice(integer);
    Some(out)
}

/// `parseDERSignature` (`PublicKey.cpp:512-524`): `30 len (02 r) (02 s)`, 8 to 72 bytes, the length byte the rest,
/// nothing after `s`.
pub(crate) fn parse_der(der: &[u8]) -> Option<([u8; 32], [u8; 32])> {
    if der.len() < 8 || der.len() > 72 || der[0] != 0x30 || usize::from(der[1]) != der.len() - 2 {
        return None;
    }
    let mut rest = &der[2..];
    let r = sig_part(&mut rest);
    let s = sig_part(&mut rest);
    match (r, s) {
        (Some(r), Some(s)) if rest.is_empty() => Some((copy_integer(r)?, copy_integer(s)?)),
        _ => None,
    }
}

/// `verifyP256ECDSA` (`PublicKey.cpp:528-565`): OpenSSL's ECDSA over the digest, the key set from its affine
/// coordinates (which refuses a point off the curve).
fn ecdsa_verify(digest: &[u8], r: &[u8; 32], s: &[u8; 32], x: &[u8], y: &[u8]) -> bool {
    use openssl::bn::BigNum;
    use openssl::ec::{EcGroup, EcKey};
    use openssl::ecdsa::EcdsaSig;
    use openssl::nid::Nid;
    let run = || -> Result<bool, openssl::error::ErrorStack> {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let (x, y) = (BigNum::from_slice(x)?, BigNum::from_slice(y)?);
        let key = EcKey::from_public_key_affine_coordinates(&group, &x, &y)?;
        let sig = EcdsaSig::from_private_components(BigNum::from_slice(r)?, BigNum::from_slice(s)?)?;
        sig.verify(digest, &key)
    };
    matches!(run(), Ok(true))
}

/// R1, `verify` for a P-256 key (`PublicKey.cpp:594-606`): strict DER, low S, ECDSA over SHA-256(`msg`).
pub(crate) fn verify_p256(key: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    if key.len() != 65 || key[0] != 0xF6 {
        return false;
    }
    let Some((r, s)) = parse_der(sig) else { return false };
    // "Only the low-S form of (r, s) and (r, n - s) is accepted" (`:598-602`): s above half the order is refused.
    if s > HALF_ORDER {
        return false;
    }
    ecdsa_verify(&Sha256::digest(msg), &r, &s, &key[1..33], &key[33..65])
}

// ---- R5: base64url --------------------------------------------------------------------------------------------------

/// The inverse of base64's alphabet (`base64.cpp:59-77`): the standard one only, `+` and `/`.
fn sextet(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// `base64urlDecode` (`base64.cpp:210-226`) with `decode` (`:146-191`): `-` and `_` become `+` and `/`, then the
/// characters up to the first `=` or the first outside the alphabet are decoded; the rest is ignored. A final group of
/// 2 or 3 characters gives 1 or 2 bytes (its spare bits are not checked).
pub(crate) fn base64url_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 3);
    let mut c4 = [0u8; 4];
    let mut i = 0;
    let group = |c4: &[u8; 4]| {
        [
            (c4[0] << 2) | ((c4[1] & 0x30) >> 4),
            ((c4[1] & 0x0F) << 4) | ((c4[2] & 0x3C) >> 2),
            ((c4[2] & 0x03) << 6) | c4[3],
        ]
    };
    for &c in data {
        let c = match c {
            b'-' => b'+',
            b'_' => b'/',
            c => c,
        };
        let Some(v) = (c != b'=').then(|| sextet(c)).flatten() else { break };
        c4[i] = v;
        i += 1;
        if i == 4 {
            out.extend_from_slice(&group(&c4));
            i = 0;
        }
    }
    if i != 0 {
        out.extend_from_slice(&group(&c4)[..i - 1]);
    }
    out
}

// ---- R4: xrpld's json::Reader ---------------------------------------------------------------------------------------

/// A port of xrpld's `json::Reader` (`json_reader.cpp`), for what `verifyPasskeySignature` asks of it: whether the
/// document parses, and its members. See [`json::parse`].
pub(crate) mod json {
    /// A value as `json::Value` holds what the reader read. Strings are bytes; an object's keys are its members'
    /// names as C strings (cut at the first NUL: `operator[](std::string)` passes `c_str()`,
    /// `json_value.cpp:1013-1023`).
    #[derive(Debug, Clone, PartialEq)]
    pub(crate) enum Json {
        Null,
        Bool(bool),
        Int(i64),
        UInt(u64),
        Real(f64),
        Str(Vec<u8>),
        Arr(Vec<Json>),
        Obj(Vec<(Vec<u8>, Json)>),
    }

    impl Json {
        /// An object's member, found by its name as a C string (`isMember`, `json_value.cpp:1089-1101`).
        pub(crate) fn member(&self, name: &[u8]) -> Option<&Json> {
            match self {
                Json::Obj(m) => m.iter().find(|(k, _)| k == cstr(name)).map(|(_, v)| v),
                _ => None,
            }
        }
    }

    /// A string as `asString()` returns it: up to its first NUL (`json_value.cpp:532-540`).
    pub(crate) fn cstr(b: &[u8]) -> &[u8] {
        b.iter().position(|&c| c == 0).map_or(b, |n| &b[..n])
    }

    /// `kNestLimit` (`json_reader.h:78`).
    const NEST_LIMIT: u32 = 25;
    const MAX_UINT: i64 = u32::MAX as i64;
    const MAX_INT: i64 = i32::MAX as i64;
    const MIN_INT: i64 = i32::MIN as i64;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Ty {
        ObjectBegin,
        ObjectEnd,
        ArrayBegin,
        ArrayEnd,
        Str,
        Integer,
        Double,
        True,
        False,
        Null,
        ArraySeparator,
        MemberSeparator,
        Comment,
        EndOfStream,
        Error,
    }

    struct Token {
        ty: Ty,
        start: usize,
        end: usize,
    }

    struct Reader<'a> {
        doc: &'a [u8],
        pos: usize,
    }

    /// `Reader::parse` (`json_reader.cpp:87-117`): the document's value, or `None` where xrpld's parse fails. Text
    /// after the root value is not read (one token is read and not checked, `:100-102`); a root that is not an object
    /// or array (or null) fails (`:104-113`).
    pub(crate) fn parse(doc: &[u8]) -> Option<Json> {
        let mut r = Reader { doc, pos: 0 };
        let root = r.read_value(0)?;
        match root {
            Json::Null | Json::Arr(_) | Json::Obj(_) => Some(root),
            _ => None,
        }
    }

    impl Reader<'_> {
        /// `getNextChar` (`:851-857`): 0 at the end.
        fn next(&mut self) -> u8 {
            match self.doc.get(self.pos) {
                Some(&c) => {
                    self.pos += 1;
                    c
                }
                None => 0,
            }
        }

        /// `*current_`: the end of a `std::string` reads as its NUL terminator.
        fn peek(&self) -> u8 {
            self.doc.get(self.pos).copied().unwrap_or(0)
        }

        /// `skipSpaces` (`:278-293`).
        fn skip_spaces(&mut self) {
            while self.pos < self.doc.len() && matches!(self.doc[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            }
        }

        /// `match` (`:296-311`).
        fn matches(&mut self, pattern: &[u8]) -> bool {
            if self.doc.len() - self.pos < pattern.len() || &self.doc[self.pos..self.pos + pattern.len()] != pattern {
                return false;
            }
            self.pos += pattern.len();
            true
        }

        /// `readToken` (`:189-275`).
        fn read_token(&mut self) -> Token {
            self.skip_spaces();
            let start = self.pos;
            let c = self.next();
            let mut ok = true;
            let mut ty = match c {
                b'{' => Ty::ObjectBegin,
                b'}' => Ty::ObjectEnd,
                b'[' => Ty::ArrayBegin,
                b']' => Ty::ArrayEnd,
                b'"' => {
                    ok = self.read_string();
                    Ty::Str
                }
                b'/' => {
                    ok = self.read_comment();
                    Ty::Comment
                }
                b'0'..=b'9' | b'-' => self.read_number(),
                b't' => {
                    ok = self.matches(b"rue");
                    Ty::True
                }
                b'f' => {
                    ok = self.matches(b"alse");
                    Ty::False
                }
                b'n' => {
                    ok = self.matches(b"ull");
                    Ty::Null
                }
                b',' => Ty::ArraySeparator,
                b':' => Ty::MemberSeparator,
                0 => Ty::EndOfStream,
                _ => {
                    ok = false;
                    Ty::Error
                }
            };
            if !ok {
                ty = Ty::Error;
            }
            Token { ty, start, end: self.pos }
        }

        /// `readComment` (`:314-353`): `/* … */` (the closing `/` required) or `// …` to the end of the line.
        fn read_comment(&mut self) -> bool {
            match self.next() {
                b'*' => {
                    while self.pos != self.doc.len() {
                        if self.next() == b'*' && self.peek() == b'/' {
                            break;
                        }
                    }
                    self.next() == b'/'
                }
                b'/' => {
                    while self.pos != self.doc.len() {
                        if matches!(self.next(), b'\r' | b'\n') {
                            break;
                        }
                    }
                    true
                }
                _ => false,
            }
        }

        /// `readNumber` (`:356-384`), after the first character: a `-` right after it is skipped, then digits and
        /// `. e E + -`, any of which makes the token a double.
        fn read_number(&mut self) -> Ty {
            let mut ty = Ty::Integer;
            if self.pos != self.doc.len() {
                if self.doc[self.pos] == b'-' {
                    self.pos += 1;
                }
                while self.pos != self.doc.len() {
                    let c = self.doc[self.pos];
                    if !c.is_ascii_digit() {
                        if !matches!(c, b'.' | b'e' | b'E' | b'+' | b'-') {
                            break;
                        }
                        ty = Ty::Double;
                    }
                    self.pos += 1;
                }
            }
            ty
        }

        /// `readString` (`:387-406`): to the first `"` not after a `\`.
        fn read_string(&mut self) -> bool {
            let mut c = 0;
            while self.pos != self.doc.len() {
                c = self.next();
                if c == b'\\' {
                    self.next();
                } else if c == b'"' {
                    break;
                }
            }
            c == b'"'
        }

        /// `skipCommentTokens` (`:169-175`).
        fn skip_comment_tokens(&mut self) -> Token {
            loop {
                let t = self.read_token();
                if t.ty != Ty::Comment {
                    return t;
                }
            }
        }

        /// `readValue` (`:119-166`): the depth is checked after the token is read.
        fn read_value(&mut self, depth: u32) -> Option<Json> {
            let t = self.skip_comment_tokens();
            if depth > NEST_LIMIT {
                return None;
            }
            match t.ty {
                Ty::ObjectBegin => self.read_object(depth),
                Ty::ArrayBegin => self.read_array(depth),
                Ty::Integer => decode_number(&self.doc[t.start..t.end]),
                Ty::Double => decode_double(&self.doc[t.start..t.end]),
                Ty::Str => decode_string(&self.doc[t.start + 1..t.end - 1]).map(Json::Str),
                Ty::True => Some(Json::Bool(true)),
                Ty::False => Some(Json::Bool(false)),
                Ty::Null => Some(Json::Null),
                _ => None,
            }
        }

        /// `readObject` (`:409-476`). The empty-object test reads the last member's name, so `{"":0,}` is read whole;
        /// a name twice fails (`:444-446`), names compared as C strings.
        fn read_object(&mut self, depth: u32) -> Option<Json> {
            let mut members: Vec<(Vec<u8>, Json)> = Vec::new();
            let mut name: Vec<u8> = Vec::new();
            loop {
                let mut t = self.read_token();
                while t.ty == Ty::Comment {
                    t = self.read_token();
                }
                if t.ty == Ty::ObjectEnd && name.is_empty() {
                    return Some(Json::Obj(members));
                }
                if t.ty != Ty::Str {
                    return None;
                }
                name = decode_string(&self.doc[t.start + 1..t.end - 1])?;
                if self.read_token().ty != Ty::MemberSeparator {
                    return None;
                }
                let key = cstr(&name).to_vec();
                if members.iter().any(|(k, _)| *k == key) {
                    return None;
                }
                let value = self.read_value(depth + 1)?;
                members.push((key, value));
                let mut comma = self.read_token();
                if !matches!(comma.ty, Ty::ObjectEnd | Ty::ArraySeparator | Ty::Comment) {
                    return None;
                }
                while comma.ty == Ty::Comment {
                    comma = self.read_token();
                }
                if comma.ty == Ty::ObjectEnd {
                    return Some(Json::Obj(members));
                }
            }
        }

        /// `readArray` (`:479-526`): `[` then spaces then `]` is empty; otherwise values separated by commas.
        fn read_array(&mut self, depth: u32) -> Option<Json> {
            let mut items = Vec::new();
            self.skip_spaces();
            if self.peek() == b']' {
                self.read_token();
                return Some(Json::Arr(items));
            }
            loop {
                items.push(self.read_value(depth + 1)?);
                let mut t = self.read_token();
                while t.ty == Ty::Comment {
                    t = self.read_token();
                }
                match t.ty {
                    Ty::ArrayEnd => return Some(Json::Arr(items)),
                    Ty::ArraySeparator => {}
                    _ => return None,
                }
            }
        }
    }

    /// `decodeNumber` (`:529-605`): digits after an optional `-`, within −2^31 … 2^32 − 1.
    fn decode_number(b: &[u8]) -> Option<Json> {
        let negative = b[0] == b'-';
        let mut i = usize::from(negative);
        if i == b.len() {
            return None;
        }
        let mut value: i64 = 0;
        while i < b.len() && value <= MAX_UINT {
            let c = b[i];
            i += 1;
            if !c.is_ascii_digit() {
                return None;
            }
            value = value * 10 + i64::from(c - b'0');
        }
        if i != b.len() {
            return None;
        }
        if negative {
            let v = -value;
            (MIN_INT..=MAX_INT).contains(&v).then_some(Json::Int(v))
        } else if value > MAX_UINT {
            None
        } else if value <= MAX_INT {
            Some(Json::Int(value))
        } else {
            Some(Json::UInt(value as u64))
        }
    }

    /// `decodeDouble` (`:608-630`): fast_float 8.2.10's `from_chars` in its general format must take the whole token
    /// (`-`, digits, an optional `.` and digits, at least one digit, an optional exponent that only counts with a
    /// digit) and give a finite value; fast_float reports a non-zero mantissa that rounds to zero as out of range too.
    fn decode_double(b: &[u8]) -> Option<Json> {
        let mut i = usize::from(b.first() == Some(&b'-'));
        let digits = |b: &[u8], from: usize| from + b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
        let int_end = digits(b, i);
        let mut nonzero = b[i..int_end].iter().any(|&c| c != b'0');
        let mut count = int_end - i;
        i = int_end;
        if b.get(i) == Some(&b'.') {
            let frac_end = digits(b, i + 1);
            nonzero |= b[i + 1..frac_end].iter().any(|&c| c != b'0');
            count += frac_end - (i + 1);
            i = frac_end;
        }
        if count == 0 {
            return None;
        }
        if matches!(b.get(i), Some(b'e' | b'E')) {
            let mut j = i + 1;
            if matches!(b.get(j), Some(b'+' | b'-')) {
                j += 1;
            }
            let exp_end = digits(b, j);
            if exp_end > j {
                i = exp_end;
            }
        }
        if i != b.len() {
            return None;
        }
        let v: f64 = std::str::from_utf8(b).ok()?.parse().ok()?;
        if v.is_infinite() || (v == 0.0 && nonzero) {
            return None;
        }
        Some(Json::Real(v))
    }

    /// `decodeString` (`:645-722`) of a string token's inside: the escapes `\" \/ \\ \b \f \n \r \t \uXXXX`; any other
    /// byte as it is.
    fn decode_string(b: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            i += 1;
            if c == b'"' {
                break;
            }
            if c != b'\\' {
                out.push(c);
                continue;
            }
            let escape = *b.get(i)?;
            i += 1;
            match escape {
                b'"' | b'/' | b'\\' => out.push(escape),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => {
                    let mut cp = hex4(b, &mut i)?;
                    // `decodeUnicodeCodePoint` (`:724-761`): a high surrogate needs a second `\u`, whatever it holds.
                    if (0xD800..=0xDBFF).contains(&cp) {
                        if b.len() - i < 6 || b[i] != b'\\' || b[i + 1] != b'u' {
                            return None;
                        }
                        i += 2;
                        let low = hex4(b, &mut i)?;
                        cp = 0x10000 + ((cp & 0x3FF) << 10) + (low & 0x3FF);
                    }
                    utf8(cp, &mut out);
                }
                _ => return None,
            }
        }
        Some(out)
    }

    /// `decodeUnicodeEscapeSequence` (`:763-806`): four hex digits.
    fn hex4(b: &[u8], i: &mut usize) -> Option<u32> {
        let digits = b.get(*i..*i + 4)?;
        *i += 4;
        digits.iter().try_fold(0u32, |acc, &c| Some(acc * 16 + char::from(c).to_digit(16)?))
    }

    /// `codePointToUTF8` (`:22-59`).
    fn utf8(cp: u32, out: &mut Vec<u8>) {
        if cp <= 0x7F {
            out.push(cp as u8);
        } else if cp <= 0x7FF {
            out.extend_from_slice(&[0xC0 | (0x1F & (cp >> 6)) as u8, 0x80 | (0x3F & cp) as u8]);
        } else if cp <= 0xFFFF {
            out.extend_from_slice(&[
                0xE0 | (0x0F & (cp >> 12)) as u8,
                0x80 | (0x3F & (cp >> 6)) as u8,
                0x80 | (0x3F & cp) as u8,
            ]);
        } else if cp <= 0x10FFFF {
            out.extend_from_slice(&[
                0xF0 | (0x07 & (cp >> 18)) as u8,
                0x80 | (0x3F & (cp >> 12)) as u8,
                0x80 | (0x3F & (cp >> 6)) as u8,
                0x80 | (0x3F & cp) as u8,
            ]);
        }
    }
}

// ---- R2, R3: a passkey signature, and which form a P-256 signature object takes -------------------------------------

/// R2, `verifyPasskeySignature` (`STTx.cpp:676-722`): `pks` is the `PasskeySignature`'s fields, `expected` the whole
/// signing data the object signs.
pub(crate) fn verify_passkey(key: &[u8], pks: &[Field<'_>], expected: &[u8]) -> bool {
    let auth = field(pks, AUTHENTICATOR_DATA).unwrap_or_default();
    let cdj = field(pks, CLIENT_DATA_JSON).unwrap_or_default();
    let Some(doc @ json::Json::Obj(_)) = json::parse(cdj) else { return false };
    // `type.asString() == "webauthn.get"`: only a string can (a number's or a bool's text cannot; an array or object
    // throws, which is false).
    if !matches!(doc.member(b"type"), Some(json::Json::Str(t)) if json::cstr(t) == b"webauthn.get") {
        return false;
    }
    let Some(json::Json::Str(challenge)) = doc.member(b"challenge") else { return false };
    if base64url_decode(json::cstr(challenge)) != expected {
        return false;
    }
    let data = [auth, &Sha256::digest(cdj)[..]].concat();
    verify_p256(key, &data, field(pks, SIGNATURE).unwrap_or_default())
}

/// R3, `verifySigObject` (`STTx.cpp:732-755`) for a P-256 key: with a `PasskeySignature`, R2 (a `TxnSignature` beside
/// it is not read); without, R1 over the `TxnSignature` (absent: empty, which fails).
pub(crate) fn verify_object(obj: &[Field<'_>], key: &[u8], data: &[u8]) -> bool {
    match get(obj, PASSKEY_SIGNATURE.0, PASSKEY_SIGNATURE.1) {
        Some(p) => inner(p).is_some_and(|pks| verify_passkey(key, &pks, data)),
        None => verify_p256(key, data, field(obj, TXN_SIGNATURE).unwrap_or_default()),
    }
}

// ---- the gates ------------------------------------------------------------------------------------------------------

/// `preflightCheckPasskey` (`Transactor.cpp:189-227`) on one signature object (the transaction, its
/// `SponsorSignature`, a `BatchSigner`, a LoanSet's `CounterpartySignature`), in its order. The rules unknown, Passkey
/// counts as on (the mempool refuses nothing for a rule it cannot see).
pub(crate) fn check_passkey(obj: &[Field<'_>]) -> Result<(), Refusal> {
    if !applies() {
        return Ok(());
    }
    let off = amendment_enabled("Passkey") == Some(false);
    let disabled = |why: &str| Err(Refusal::Invalid(ter::reason_with("temDISABLED", why)));
    let spk = field(obj, SIGNING_PUB_KEY).unwrap_or_default();
    if off && is_p256_key(spk) {
        return disabled("a P-256 signing key without Passkey");
    }
    if off {
        let signers = get(obj, SIGNERS.0, SIGNERS.1).and_then(inner).unwrap_or_default();
        let p256 = |m: &Field<'_>| {
            inner(m).is_some_and(|s| is_p256_key(field(&s, SIGNING_PUB_KEY).unwrap_or_default()))
        };
        if signers.iter().any(p256) {
            return disabled("a P-256 multi-signer without Passkey");
        }
    }
    if get(obj, PASSKEY_SIGNATURE.0, PASSKEY_SIGNATURE.1).is_some() {
        if off {
            return disabled("a PasskeySignature without Passkey");
        }
        if !is_p256_key(spk) || get(obj, TXN_SIGNATURE.0, TXN_SIGNATURE.1).is_some() {
            return Err(Refusal::Invalid(ter::reason_with("temMALFORMED", "misplaced PasskeySignature")));
        }
    }
    Ok(())
}

/// The template rules xrpld applies as it builds the transaction (`STObject::applyTemplate`, `STObject.cpp:161-206`;
/// "invalidTransaction" at submit): a `PasskeySignature` holds exactly `PasskeyID`, `AuthenticatorData`,
/// `ClientDataJSON` and `Signature` (`InnerObjectFormats.cpp:162-169`) and stands only among a transaction's own fields
/// (`TxFormats.cpp:33`; an inner Batch transaction is one), never in a `Signer`, `BatchSigner`,
/// `CounterpartySignature` or `SponsorSignature` (`InnerObjectFormats.cpp:21-27`, `:139-146`, `:171-177`,
/// `:190-196`); a `PasskeyListSet` has `Passkeys` (`transactions.macro:1394`), each entry its `PasskeyID` and
/// `PublicKey` and nothing else (`:155-160`).
pub(crate) fn structure(top: &[Field<'_>], tt: u16) -> Result<(), String> {
    if !applies() {
        return Ok(());
    }
    if tt == TT_PASSKEY_LIST_SET && get(top, PASSKEYS.0, PASSKEYS.1).is_none() {
        return Err("invalidTransaction: Field 'Passkeys' is required but missing.".into());
    }
    // A `Passkey` entry holds exactly `PasskeyID` and `PublicKey` (`InnerObjectFormats.cpp:155-160`).
    for entry in members(top, PASSKEYS) {
        for (f, name) in [(PASSKEY_ID, "PasskeyID"), (PUBLIC_KEY, "PublicKey")] {
            if get(&entry, f.0, f.1).is_none() {
                return Err(format!("invalidTransaction: Field '{name}' is required but missing."));
            }
        }
        if entry.len() != 2 {
            return Err("invalidTransaction: a field found in disallowed location in Passkey.".into());
        }
    }
    let disallowed = || Err("invalidTransaction: Field 'PasskeySignature' found in disallowed location.".to_string());
    let has = |o: &[Field<'_>]| get(o, PASSKEY_SIGNATURE.0, PASSKEY_SIGNATURE.1).is_some();
    // An object that may not hold one, and the Signers in it.
    let check = |o: &[Field<'_>]| -> Result<(), String> {
        if has(o) || members(o, SIGNERS).iter().any(|s| has(s)) {
            return disallowed();
        }
        Ok(())
    };
    let inner_txs = members(top, (15, 30));
    for tx in std::iter::once(top).chain(inner_txs.iter().map(Vec::as_slice)) {
        if let Some(p) = get(tx, PASSKEY_SIGNATURE.0, PASSKEY_SIGNATURE.1) {
            let pks = inner(p).unwrap_or_default();
            let required = [
                (PASSKEY_ID, "PasskeyID"),
                (AUTHENTICATOR_DATA, "AuthenticatorData"),
                (CLIENT_DATA_JSON, "ClientDataJSON"),
                (SIGNATURE, "Signature"),
            ];
            for (f, name) in required {
                if get(&pks, f.0, f.1).is_none() {
                    return Err(format!("invalidTransaction: Field '{name}' is required but missing."));
                }
            }
            if pks.len() != required.len() {
                return Err("invalidTransaction: a field found in disallowed location in PasskeySignature.".into());
            }
        }
        for s in members(tx, SIGNERS) {
            check(&s)?;
        }
        for role in [(14, 37), (14, 38)] {
            if let Some(o) = get(tx, role.0, role.1).and_then(inner) {
                check(&o)?;
            }
        }
    }
    for b in members(top, (15, 31)) {
        check(&b)?;
    }
    Ok(())
}

/// The members of an array field, each an object's fields.
fn members<'a>(o: &[Field<'a>], f: (u8, u8)) -> Vec<Vec<Field<'a>>> {
    get(o, f.0, f.1).and_then(inner).unwrap_or_default().iter().filter_map(inner).collect()
}

/// `SetPasskeyList::preflight` (`SetPasskeyList.cpp:30-79`): at least one entry; each with a `PasskeyID` and a
/// `PublicKey`, neither seen before in the list, the key P-256 by its shape (`publicKeyType`: an off-curve point
/// passes). Each refusal `temMALFORMED`.
pub(crate) fn list_set_preflight(top: &[Field<'_>]) -> Result<(), Refusal> {
    let malformed = |why: &str| Err(Refusal::Invalid(ter::reason_with("temMALFORMED", why)));
    let entries = get(top, PASSKEYS.0, PASSKEYS.1).and_then(inner).unwrap_or_default();
    if entries.is_empty() {
        return malformed("empty passkeys array");
    }
    let (mut ids, mut keys): (Vec<&[u8]>, Vec<&[u8]>) = (Vec::new(), Vec::new());
    for e in &entries {
        let f = inner(e).unwrap_or_default();
        let (Some(id), Some(pk)) = (field(&f, PASSKEY_ID), field(&f, PUBLIC_KEY)) else {
            return malformed("missing required fields");
        };
        if ids.contains(&id) {
            return malformed("duplicate PasskeyID");
        }
        ids.push(id);
        if keys.contains(&pk) {
            return malformed("duplicate PublicKey");
        }
        keys.push(pk);
        if !(pk.len() == 65 && pk[0] == 0xF6) {
            return malformed("invalid P256 public key");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::json::{parse, Json};
    use super::*;

    #[test]
    fn der_is_strict() {
        let int = |b: &[u8]| [&[0x02, b.len() as u8][..], b].concat();
        let seq = |r: &[u8], s: &[u8]| {
            let body = [int(r), int(s)].concat();
            [&[0x30, body.len() as u8][..], &body].concat()
        };
        let one = [0x01; 32];
        assert!(parse_der(&seq(&one, &one)).is_some());
        // A leading zero only where the high bit needs it.
        let high = [0x80; 32];
        assert!(parse_der(&seq(&[&[0][..], &high].concat(), &one)).is_some());
        assert!(parse_der(&seq(&[&[0][..], &one].concat(), &one)).is_none(), "padded");
        assert!(parse_der(&seq(&high, &one)).is_none(), "negative");
        assert!(parse_der(&seq(&[0], &one)).is_none(), "zero");
        assert!(parse_der(&seq(&[0x01; 33], &one)).is_none(), "33 bytes without a leading zero");
        assert!(parse_der(&[seq(&one, &one), vec![0]].concat()).is_none(), "a byte after");
        let mut long = seq(&one, &one);
        long[1] += 1;
        assert!(parse_der(&long).is_none(), "the length byte not the rest");
        assert!(parse_der(&seq(&[0x05], &[0x07])).is_some(), "short integers right-aligned");
        assert_eq!(parse_der(&seq(&[0x05], &[0x07])).unwrap().1[31], 7);
    }

    #[test]
    fn base64url_as_xrpld_decodes() {
        assert_eq!(base64url_decode(b"AQID"), vec![1, 2, 3]);
        assert_eq!(base64url_decode(b"AQI"), vec![1, 2]);
        assert_eq!(base64url_decode(b"AQ"), vec![1]);
        assert_eq!(base64url_decode(b"A"), Vec::<u8>::new());
        assert_eq!(base64url_decode(b"_-8"), base64url_decode(b"/+8"), "both alphabets");
        assert_eq!(base64url_decode(b"AQID=junk"), vec![1, 2, 3]);
        assert_eq!(base64url_decode(b"AQID!AQID"), vec![1, 2, 3], "stops at the first character outside");
        assert_eq!(base64url_decode(b"AR"), vec![1], "spare bits ignored");
    }

    #[test]
    fn json_reader_as_xrpld_reads() {
        let obj = |s: &str| matches!(parse(s.as_bytes()), Some(Json::Obj(_)));
        assert!(obj(r#"{"a":1}"#));
        assert!(obj("{ /* c */ \"a\" : 1 // x\n }"));
        assert!(obj(r#"{"a":1} anything ]"#), "text after the root is not read");
        assert!(obj(r#"{"":1,}"#), "a trailing comma after a member named \"\"");
        assert!(!obj(r#"{"a":1,}"#), "a trailing comma");
        assert!(!obj(r#"{"a":1,"a":2}"#), "a name twice");
        assert!(!obj("{\"a\\u0000x\":1,\"a\":2}"), "names compared as C strings");
        assert!(!obj(r#"{"a":[1,]}"#));
        assert!(obj(r#"{"a":[]}"#) && obj(r#"{"a":[ ]}"#) && !obj(r#"{"a":[/*c*/]}"#));
        assert!(obj(r#"{"n":[0,-0,007,4294967295,-2147483648]}"#));
        assert!(!obj(r#"{"n":4294967296}"#) && !obj(r#"{"n":-2147483649}"#));
        assert!(obj(r#"{"n":[1.5,1e5,1.,-0.5e-3,1E+2,2.2250738585072014e-308,5e-324]}"#));
        assert!(!obj(r#"{"n":1e400}"#) && !obj(r#"{"n":1e-400}"#) && obj(r#"{"n":0e-400}"#));
        assert!(!obj(r#"{"n":1-2}"#) && !obj(r#"{"n":--1}"#) && !obj(r#"{"n":-}"#) && !obj(r#"{"n":1e}"#));
        assert!(obj(r#"{"s":"\"\/\\\b\f\n\r\té😀"}"#));
        assert!(!obj(r#"{"s":"\x"}"#) && !obj(r#"{"s":"\ud83d"}"#) && !obj(r#"{"s":"\u12"}"#));
        assert!(obj("{\"s\":\"raw\ncontrol\u{1}\"}"));
        let deep = |n: usize| format!("{{\"n\":{}0{}}}", "[".repeat(n), "]".repeat(n));
        assert!(obj(&deep(24)) && !obj(&deep(25)));
        assert!(!obj("[1]") && matches!(parse(b"[1]"), Some(Json::Arr(_))));
        assert!(parse(b"\"s\"").is_none() && parse(b"7").is_none() && parse(b"").is_none());
        assert_eq!(parse(br#"{"t":"a\u0000b"}"#).unwrap().member(b"t"), Some(&Json::Str(b"a\0b".to_vec())));
        let s = "{\"s\":\"\\ud83d\\ude00\"}";
        assert_eq!(parse(s.as_bytes()).unwrap().member(b"s"), Some(&Json::Str("😀".as_bytes().to_vec())));
    }
}
