//! Feature `pq`: the curve secp256k1 of AlphaNet's secret ballots and of 3.5.0's encrypted balances, as the ledger crate asks for it
//! (`xrpl_ledger::tx::alphanet::ballots`, `…::confidential_curve`): what XRPLF's library mpt-crypto 1.0.2 checks, on the crate `k256`. A verifier only: nothing here
//! is secret, so nothing here takes care to run in constant time.
//!
//! Numbers and points are read as that library reads them: a number is 1 to the order less one, a point has 33 bytes, and the point at
//! infinity has no spelling, so what would come out as one is refused.

use std::sync::OnceLock;

use k256::elliptic_curve::PrimeField;
use k256::{ProjectivePoint as Point, PublicKey, Scalar};
use sha2::{Digest, Sha256};
use xrpl_ledger::tx::alphanet::ballots::Curve;

/// The library's checks, in Rust.
pub struct Secp256k1;

const BITS: usize = 64;

/// `secp256k1_ec_pubkey_parse`, of a compressed point.
fn point(b: &[u8]) -> Option<Point> {
    let compressed = b.len() == 33 && matches!(b[0], 2 | 3);
    compressed.then(|| PublicKey::from_sec1_bytes(b).ok())?.map(|k| k.to_projective())
}

fn spelled(p: &Point) -> Option<[u8; 33]> {
    PublicKey::from_affine(p.to_affine()).ok()?.to_sec1_bytes().as_ref().try_into().ok()
}

/// `secp256k1_ec_seckey_verify`: a number that is not zero and below the order.
fn number(b: &[u8]) -> Option<Scalar> {
    let b: [u8; 32] = b.try_into().ok()?;
    Option::<Scalar>::from(Scalar::from_repr(b.into())).filter(|s| *s != Scalar::ZERO)
}

/// `secp256k1_mpt_scalar_reduce32`: a hash as a number.
fn reduced(h: &[u8; 32]) -> Scalar {
    let part = |b: &[u8]| Scalar::from(b.iter().fold(0u128, |n, b| n << 8 | u128::from(*b)));
    part(&h[..16]) * (Scalar::from(u128::MAX) + Scalar::ONE) + part(&h[16..])
}

/// A point that the library could hold.
fn finite(p: Point) -> Option<Point> {
    (p != Point::IDENTITY).then_some(p)
}

fn hashed(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    parts.iter().for_each(|p| h.update(p));
    h.finalize().into()
}

/// A challenge: these points after a name, and what the proof is about.
fn challenge(name: &str, points: &[Point], about: &[u8; 32]) -> Option<Scalar> {
    let points = points.iter().map(spelled).collect::<Option<Vec<_>>>()?.concat();
    Some(reduced(&hashed(&[name.as_bytes(), &points, about])))
}

/// `secp256k1_mpt_hash_to_point_nums`: a point whose logarithm nobody knows.
fn from_name(label: &str, n: u32) -> Point {
    let tried = (0u32..).find_map(|again| {
        let h = hashed(&[b"MPT_BULLETPROOF_V1_NUMS", b"secp256k1", label.as_bytes(), &n.to_be_bytes(), &again.to_be_bytes()]);
        point(&[&[2], &h[..]].concat())
    });
    tried.unwrap_or(Point::GENERATOR)
}

fn pair(b: &[u8]) -> Option<(Point, Point)> {
    (b.len() == 66).then(|| Some((point(&b[..33])?, point(&b[33..])?)))?
}

fn both(a: Point, b: Point) -> Option<Vec<u8>> {
    Some([spelled(&a)?, spelled(&b)?].concat())
}

impl Curve for Secp256k1 {
    /// `mpt_encrypt_amount`.
    fn encrypt(&self, amount: u64, key: &[u8], blinding: &[u8]) -> Option<Vec<u8>> {
        let (key, r) = (point(key)?, number(blinding)?);
        both(Point::GENERATOR * r, key * r + Point::GENERATOR * Scalar::from(amount))
    }
    /// `secp256k1_elgamal_add`.
    fn sum(&self, a: &[u8], b: &[u8]) -> Option<Vec<u8>> {
        let ((a1, a2), (b1, b2)) = (pair(a)?, pair(b)?);
        both(a1 + b1, a2 + b2)
    }
    /// `secp256k1_elgamal_subtract`.
    fn difference(&self, a: &[u8], b: &[u8]) -> Option<Vec<u8>> {
        let ((a1, a2), (b1, b2)) = (pair(a)?, pair(b)?);
        both(a1 - b1, a2 - b2)
    }
    /// `generate_canonical_encrypted_zero`.
    fn nothing(&self, key: &[u8], who: &[u8; 20], token: &[u8; 24]) -> Option<Vec<u8>> {
        let hashes = std::iter::successors(Some(hashed(&[b"EncZero", who, token])), |h| Some(hashed(&[h])));
        let r = hashes.take(1 << 10).find(|h| number(h).is_some())?;
        self.encrypt(0, key, &r)
    }
    fn owns(&self, key: &[u8], proof: &[u8], about: &[u8; 32]) -> bool {
        owns(key, proof, about).unwrap_or(false)
    }
    fn holds(&self, amount: u64, key: &[u8], ciphertext: &[u8], proof: &[u8], about: &[u8; 32]) -> bool {
        holds(amount, key, ciphertext, proof, about).unwrap_or(false)
    }
    fn in_range(&self, commitments: &[&[u8]], proof: &[u8], about: &[u8; 32]) -> bool {
        in_range(commitments, proof, about).unwrap_or(false)
    }
    fn linked(&self, keys: &[&[u8]], first: &[u8], seconds: &[&[u8]], commitment: &[u8], proof: &[u8], about: &[u8; 32]) -> bool {
        // The part about a balance is always the same: a key, a number and a ciphertext that everybody knows.
        let g = Point::GENERATOR;
        let balance = Balance { key: g, commitment: from_name("H", 0), held: (g, g) };
        linked(keys, first, seconds, commitment, &balance, proof, about).unwrap_or(false)
    }
    /// `mpt_verify_send_proof`.
    fn can_send(&self, keys: &[&[u8]], first: &[u8], seconds: &[&[u8]], [amount, of_balance]: [&[u8]; 2], balance: &[u8], (link, range): (&[u8], &[u8]), about: &[u8; 32]) -> bool {
        let says = || {
            let balance = Balance { key: point(keys.first()?)?, commitment: point(of_balance)?, held: pair(balance)? };
            let left = spelled(&(balance.commitment - point(amount)?))?;
            Some(linked(keys, first, seconds, amount, &balance, link, about)? && in_range(&[amount, &left], range, about)?)
        };
        says().unwrap_or(false)
    }
    /// `mpt_verify_convert_back_proof`.
    fn has_left(&self, key: &[u8], balance: &[u8], commitment: &[u8], amount: u64, (link, range): (&[u8], &[u8]), about: &[u8; 32]) -> bool {
        let says = || {
            let balance = Balance { key: point(key)?, commitment: point(commitment)?, held: pair(balance)? };
            let left = spelled(&(balance.commitment - Point::GENERATOR * Scalar::from(amount)))?;
            Some(opens(&balance, link, about)? && in_range(&[&left], range, about)?)
        };
        says().unwrap_or(false)
    }
}

/// Whose balance a proof is about: the key, a commitment to the balance, and the balance as the ledger has it.
struct Balance {
    key: Point,
    commitment: Point,
    held: (Point, Point),
}

/// `secp256k1_compact_convertback_verify`: the commitment is of the balance.
fn opens(of: &Balance, proof: &[u8], about: &[u8; 32]) -> Option<bool> {
    let g = Point::GENERATOR;
    let [e, z_b, z_rho, z_sk] = proof.chunks(32).map(number).collect::<Option<Vec<_>>>()?.try_into().ok()?;
    let (b1, b2) = of.held;
    let made = [g * z_sk - of.key * e, g * z_b + b1 * z_sk - b2 * e, g * z_b + from_name("H", 0) * z_rho - of.commitment * e];
    Some(challenge("CMPT_CONVERTBACK_SIGMA", &[&[of.key, b1, b2, of.commitment][..], &made].concat(), about)? == e)
}

/// `secp256k1_mpt_pok_sk_verify`.
fn owns(key: &[u8], proof: &[u8], about: &[u8; 32]) -> Option<bool> {
    let (e, s) = proof.split_at_checked(32)?;
    let (key, e, s) = (point(key)?, number(e)?, number(s)?);
    Some(challenge("CMPT_POK_SK_REGISTER", &[key, Point::GENERATOR * s - key * e], about)? == e)
}

/// `secp256k1_compact_clawback_verify`.
fn holds(amount: u64, key: &[u8], ciphertext: &[u8], proof: &[u8], about: &[u8; 32]) -> Option<bool> {
    let (e, z) = proof.split_at_checked(32)?;
    let (key, (c1, c2), e, z) = (point(key)?, pair(ciphertext)?, number(e)?, number(z)?);
    let told = Point::GENERATOR * Scalar::from(amount);
    let rest = finite(c2 - told)?;
    // An amount of zero has no point: 33 bytes of zero stand for it.
    let told = if amount == 0 { [0; 33] } else { spelled(&told)? };
    let said = [key, c1, c2].iter().map(spelled).collect::<Option<Vec<_>>>()?.concat();
    let made = [spelled(&(Point::GENERATOR * z - key * e))?, spelled(&(c1 * z - rest * e))?].concat();
    Some(reduced(&hashed(&[b"CMPT_CLAWBACK_SIGMA", &said, &told, &made, about])) == e)
}

/// `secp256k1_compact_standard_verify` (and `verifyBallotVoteLinkage`): the ciphertexts and the commitment are of one amount, and the other
/// commitment is of the balance.
fn linked(keys: &[&[u8]], first: &[u8], seconds: &[&[u8]], commitment: &[u8], of: &Balance, proof: &[u8], about: &[u8; 32]) -> Option<bool> {
    let g = Point::GENERATOR;
    let n = proof.chunks(32).map(number).collect::<Option<Vec<_>>>()?;
    let [e, z_m, z_r, z_b, z_rb, z_sk] = n.try_into().ok()?;
    let read = |all: &[&[u8]]| all.iter().map(|b| point(b)).collect::<Option<Vec<_>>>();
    let (keys, seconds, first, commitment) = (read(keys)?, read(seconds)?, point(first)?, point(commitment)?);
    let h = from_name("H", 0);
    let (b1, b2) = of.held;
    let mut all = keys.clone();
    all.extend([of.key, first]);
    all.extend(&seconds);
    all.extend([commitment, of.commitment, b1, b2, g * z_r - first * e]);
    all.extend(keys.iter().zip(&seconds).map(|(key, second)| *key * z_r + g * z_m - *second * e));
    all.extend([
        g * z_m + h * z_r - commitment * e,
        g * z_b + h * z_rb - of.commitment * e,
        g * z_sk - of.key * e,
        b1 * z_sk + g * z_b - b2 * e,
    ]);
    Some(challenge("CMPT_SEND_SIGMA", &all, about)? == e)
}

/// The points of a range proof of two values, and the hash of those that a proof of n numbers uses.
struct Bases {
    g: Vec<Point>,
    h: Vec<Point>,
    u: Point,
    blind: Point,
}

fn bases() -> &'static Bases {
    static BASES: OnceLock<Bases> = OnceLock::new();
    let row = |label| (0..2 * BITS as u32).map(|i| from_name(label, i)).collect();
    BASES.get_or_init(|| Bases { g: row("BP_G"), h: row("BP_H"), u: from_name("BP_U", 0), blind: from_name("H", 0) })
}

fn powers(of: Scalar, n: usize) -> Vec<Scalar> {
    std::iter::successors(Some(Scalar::ONE), |p| Some(*p * of)).take(n).collect()
}

/// `mpt_verify_aggregated_bulletproof`, `secp256k1_bulletproof_verify_agg`: each of one or two commitments is to a number of 64 bits. The
/// last equation is put together per base, so that each base is multiplied once.
fn in_range(commitments: &[&[u8]], proof: &[u8], about: &[u8; 32]) -> Option<bool> {
    let m = commitments.len();
    if !matches!(m, 1 | 2) {
        return None;
    }
    let (n, rounds) = (m * BITS, if m == 1 { 6 } else { 7 });
    let values = commitments.iter().map(|c| point(c)).collect::<Option<Vec<_>>>()?;
    let (points, numbers) = proof.split_at_checked(33 * (4 + 2 * rounds))?;
    let numbers = numbers.chunks(32).map(number).collect::<Option<Vec<_>>>()?;
    let [a, b, t, tau, mu] = numbers.try_into().ok()?;
    let read = points.chunks(33).map(point).collect::<Option<Vec<_>>>()?;
    let ([pa, ps, t1, t2], folds) = (<[Point; 4]>::try_from(&read[..4]).ok()?, &read[4..]);
    let (left, right) = folds.split_at(rounds);
    let (as_, t12) = points[..132].split_at(66);

    let base = bases();
    let (gs, hs) = (&base.g[..n], &base.h[..n]);
    let spell = |all: &[Point]| Some(all.iter().map(spelled).collect::<Option<Vec<_>>>()?.concat());
    let digest = hashed(&[&spelled(&base.blind)?, &spell(gs)?, &spell(hs)?]);
    let start = [b"MPT_BULLETPROOF_RANGE", &digest[..], &(BITS as u32).to_be_bytes(), &(m as u32).to_be_bytes(), &commitments.concat(), as_].concat();
    let some = |s: Scalar| (s != Scalar::ZERO).then_some(s);
    let bytes = |s: &Scalar| -> [u8; 32] { s.to_repr().into() };
    let y = some(reduced(&hashed(&[&start, about])))?;
    let z = some(reduced(&hashed(&[&start, &bytes(&y), about])))?;
    let x = some(reduced(&hashed(&[as_, &bytes(&y), &bytes(&z), t12, about])))?;

    // The polynomial's value at x.
    let zs = powers(z, m + 3);
    let ys = powers(y, n);
    let all_y: Scalar = ys.iter().sum();
    let twos = Scalar::from(u64::MAX);
    let delta = (z - zs[2]) * all_y - (0..m).map(|j| zs[j + 3] * twos).sum::<Scalar>();
    let g = Point::GENERATOR;
    let of_values: Point = values.iter().enumerate().map(|(j, v)| *v * zs[j + 2]).sum();
    if g * t + base.blind * tau != of_values + g * delta + t1 * x + t2 * (x * x) {
        return None;
    }

    // The inner product: every round halves the rows by its own challenge.
    let id = hashed(&[as_, t12, &bytes(&y), &bytes(&z), &bytes(&x), &bytes(&t), about]);
    let ux = some(reduced(&hashed(&[&id, &bytes(&t)])))?;
    let mut last = id;
    let mut us = Vec::with_capacity(rounds);
    for (l, r) in left.iter().zip(right) {
        let u = some(reduced(&hashed(&[&last, &spelled(l)?, &spelled(r)?])))?;
        last = bytes(&u);
        us.push((u, Option::<Scalar>::from(u.invert())?));
    }
    let back = powers(Option::<Scalar>::from(y.invert())?, n);
    let mut sum = pa + ps * x + base.u * ((t - a * b) * ux) - base.blind * mu;
    for k in 0..n {
        let folded = |flip: bool| (0..rounds).fold(Scalar::ONE, |s, j| s * if (k >> (rounds - 1 - j) & 1 == 1) != flip { us[j].0 } else { us[j].1 });
        let two = Scalar::from(1u64 << (k % BITS));
        sum += gs[k] * -(z + a * folded(false));
        sum += hs[k] * (z + (zs[k / BITS + 2] * two - b * folded(true)) * back[k]);
    }
    for ((u, inverse), (l, r)) in us.iter().zip(left.iter().zip(right)) {
        sum += *l * (*u * u) + *r * (*inverse * inverse);
    }
    Some(sum == Point::IDENTITY)
}
