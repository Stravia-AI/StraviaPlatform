//! Pure-Rust NIST P-256 (secp256r1) ES256 / RFC 6979 / RFC 9449 DPoP support
//! for the Google AI Ultra (Pi) channel.
//!
//! Keeps zero extra crate dependencies while producing standard JWK EC P-256
//! keypairs and raw `R || S` (64-byte) ES256 signatures accepted by Google's
//! OAuth 2.0 token endpoint (`https://oauth2.googleapis.com/token`).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// ── NIST P-256 (secp256r1) domain parameters (little-endian [u64; 4]) ────────

const P: [u64; 4] = [
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
];

const N: [u64; 4] = [
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
];

const GX: [u64; 4] = [
    0xf4a1_3945_d898_c296,
    0x7703_7d81_2deb_33a0,
    0xf8bc_e6e5_63a4_40f2,
    0x6b17_d1f2_e12c_4247,
];

const GY: [u64; 4] = [
    0xcbb6_4068_37bf_51f5,
    0x2bce_3357_6b31_5ece,
    0x8ee7_eb4a_7c0f_9e16,
    0x4fe3_42e2_fe1a_7f9b,
];

const ZERO: [u64; 4] = [0, 0, 0, 0];
const ONE: [u64; 4] = [1, 0, 0, 0];

const P_PRIME: u64 = compute_m_prime(P[0]);
const N_PRIME: u64 = compute_m_prime(N[0]);
const P_R2: [u64; 4] = compute_r2(P);
const N_R2: [u64; 4] = compute_r2(N);
const P_MINUS_2: [u64; 4] = sub_raw(P, [2, 0, 0, 0]).0;
const N_MINUS_2: [u64; 4] = sub_raw(N, [2, 0, 0, 0]).0;

const fn compute_m_prime(m0: u64) -> u64 {
    let mut inv: u64 = 1;
    let mut i = 0;
    while i < 6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(inv)));
        i += 1;
    }
    inv.wrapping_neg()
}

const fn cmp_u256(a: [u64; 4], b: [u64; 4]) -> i32 {
    let mut i = 4;
    while i > 0 {
        i -= 1;
        if a[i] < b[i] {
            return -1;
        }
        if a[i] > b[i] {
            return 1;
        }
    }
    0
}

const fn add_raw(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], bool) {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    let mut i = 0;
    while i < 4 {
        let sum = (a[i] as u128) + (b[i] as u128) + carry;
        out[i] = sum as u64;
        carry = sum >> 64;
        i += 1;
    }
    (out, carry != 0)
}

const fn sub_raw(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], bool) {
    let mut out = [0u64; 4];
    let mut borrow = 0u128;
    let mut i = 0;
    while i < 4 {
        let lhs = a[i] as u128;
        let rhs = (b[i] as u128) + borrow;
        if lhs >= rhs {
            out[i] = (lhs - rhs) as u64;
            borrow = 0;
        } else {
            out[i] = ((1u128 << 64) + lhs - rhs) as u64;
            borrow = 1;
        }
        i += 1;
    }
    (out, borrow != 0)
}

const fn mod_add(a: [u64; 4], b: [u64; 4], m: [u64; 4]) -> [u64; 4] {
    let (sum, carry) = add_raw(a, b);
    if carry || cmp_u256(sum, m) >= 0 {
        sub_raw(sum, m).0
    } else {
        sum
    }
}

const fn mod_sub(a: [u64; 4], b: [u64; 4], m: [u64; 4]) -> [u64; 4] {
    let (diff, borrow) = sub_raw(a, b);
    if borrow { add_raw(diff, m).0 } else { diff }
}

const fn compute_r2(m: [u64; 4]) -> [u64; 4] {
    // Both P and N satisfy 2^255 < m < 2^256, so 2^256 mod m == 2^256 - m == 0 - m (wrapping).
    let (mut cur, _) = sub_raw(ZERO, m);
    let mut i = 0;
    while i < 256 {
        cur = mod_add(cur, cur, m);
        i += 1;
    }
    cur
}

fn mont_mul(a: [u64; 4], b: [u64; 4], m: [u64; 4], m_prime: u64) -> [u64; 4] {
    let mut t = [0u64; 5];
    for ai in a {
        let mut c = 0u128;
        for j in 0..4 {
            let p = (t[j] as u128) + (ai as u128) * (b[j] as u128) + c;
            t[j] = p as u64;
            c = p >> 64;
        }
        let p = (t[4] as u128) + c;
        t[4] = p as u64;
        let carry_top = (p >> 64) as u64;

        let u = t[0].wrapping_mul(m_prime);
        let p = (t[0] as u128) + (u as u128) * (m[0] as u128);
        let mut c = p >> 64;
        for j in 1..4 {
            let p = (t[j] as u128) + (u as u128) * (m[j] as u128) + c;
            t[j - 1] = p as u64;
            c = p >> 64;
        }
        let p = (t[4] as u128) + c;
        t[3] = p as u64;
        t[4] = carry_top + (p >> 64) as u64;
    }
    let out = [t[0], t[1], t[2], t[3]];
    if t[4] != 0 || cmp_u256(out, m) >= 0 {
        sub_raw(out, m).0
    } else {
        out
    }
}

fn to_mont(a: [u64; 4], m: [u64; 4], m_prime: u64, r2: [u64; 4]) -> [u64; 4] {
    mont_mul(a, r2, m, m_prime)
}

fn from_mont(a: [u64; 4], m: [u64; 4], m_prime: u64) -> [u64; 4] {
    mont_mul(a, ONE, m, m_prime)
}

fn mont_pow(base: [u64; 4], exp: [u64; 4], m: [u64; 4], m_prime: u64, r2: [u64; 4]) -> [u64; 4] {
    let mut result = to_mont(ONE, m, m_prime, r2);
    let mut cur = base;
    for limb in exp {
        for bit in 0..64 {
            if (limb >> bit) & 1 == 1 {
                result = mont_mul(result, cur, m, m_prime);
            }
            cur = mont_mul(cur, cur, m, m_prime);
        }
    }
    result
}

// ── Field (mod P) helpers in Montgomery form ─────────────────────────────────

#[inline]
fn fp_to_mont(a: [u64; 4]) -> [u64; 4] {
    to_mont(a, P, P_PRIME, P_R2)
}

#[inline]
fn fp_from_mont(a: [u64; 4]) -> [u64; 4] {
    from_mont(a, P, P_PRIME)
}

#[inline]
fn fp_add(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    mod_add(a, b, P)
}

#[inline]
fn fp_sub(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    mod_sub(a, b, P)
}

#[inline]
fn fp_mul(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    mont_mul(a, b, P, P_PRIME)
}

#[inline]
fn fp_sq(a: [u64; 4]) -> [u64; 4] {
    mont_mul(a, a, P, P_PRIME)
}

fn fp_inv(a: [u64; 4]) -> [u64; 4] {
    mont_pow(a, P_MINUS_2, P, P_PRIME, P_R2)
}

// ── Scalar (mod N) helpers ───────────────────────────────────────────────────

fn fn_mul(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let am = to_mont(a, N, N_PRIME, N_R2);
    let bm = to_mont(b, N, N_PRIME, N_R2);
    from_mont(mont_mul(am, bm, N, N_PRIME), N, N_PRIME)
}

fn fn_inv(a: [u64; 4]) -> [u64; 4] {
    let am = to_mont(a, N, N_PRIME, N_R2);
    from_mont(mont_pow(am, N_MINUS_2, N, N_PRIME, N_R2), N, N_PRIME)
}

fn fn_add(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    mod_add(a, b, N)
}

// ── Jacobian curve point arithmetic (coordinates in Montgomery form mod P) ──

#[derive(Clone, Copy)]
struct JacobianPoint {
    x: [u64; 4],
    y: [u64; 4],
    z: [u64; 4],
}

impl JacobianPoint {
    fn infinity() -> Self {
        Self {
            x: ZERO,
            y: fp_to_mont(ONE),
            z: ZERO,
        }
    }

    fn from_affine(x: [u64; 4], y: [u64; 4]) -> Self {
        Self {
            x: fp_to_mont(x),
            y: fp_to_mont(y),
            z: fp_to_mont(ONE),
        }
    }

    fn is_infinity(&self) -> bool {
        self.z == ZERO
    }

    /// `dbl-2001-b` for a = -3.
    fn double(&self) -> Self {
        if self.is_infinity() || self.y == ZERO {
            return Self::infinity();
        }
        let delta = fp_sq(self.z);
        let gamma = fp_sq(self.y);
        let beta = fp_mul(self.x, gamma);
        let x_minus_delta = fp_sub(self.x, delta);
        let x_plus_delta = fp_add(self.x, delta);
        let alpha_base = fp_mul(x_minus_delta, x_plus_delta);
        let alpha = fp_add(fp_add(alpha_base, alpha_base), alpha_base); // 3 * (X - Z^2)(X + Z^2)

        let beta2 = fp_add(beta, beta);
        let beta4 = fp_add(beta2, beta2);
        let beta8 = fp_add(beta4, beta4);

        let x3 = fp_sub(fp_sq(alpha), beta8);
        let y_plus_z = fp_add(self.y, self.z);
        let z3 = fp_sub(fp_sub(fp_sq(y_plus_z), gamma), delta);
        let gamma_sq = fp_sq(gamma);
        let gamma_sq2 = fp_add(gamma_sq, gamma_sq);
        let gamma_sq4 = fp_add(gamma_sq2, gamma_sq2);
        let gamma_sq8 = fp_add(gamma_sq4, gamma_sq4);
        let y3 = fp_sub(fp_mul(alpha, fp_sub(beta4, x3)), gamma_sq8);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    /// Complete Jacobian addition handling infinity, doubling, and negation.
    fn add(&self, other: &Self) -> Self {
        if self.is_infinity() {
            return *other;
        }
        if other.is_infinity() {
            return *self;
        }
        let z1z1 = fp_sq(self.z);
        let z2z2 = fp_sq(other.z);
        let u1 = fp_mul(self.x, z2z2);
        let u2 = fp_mul(other.x, z1z1);
        let s1 = fp_mul(self.y, fp_mul(other.z, z2z2));
        let s2 = fp_mul(other.y, fp_mul(self.z, z1z1));
        let h = fp_sub(u2, u1);
        let r = fp_sub(s2, s1);
        if h == ZERO {
            if r == ZERO {
                return self.double();
            }
            return Self::infinity();
        }
        let hh = fp_sq(h);
        let hhh = fp_mul(h, hh);
        let v = fp_mul(u1, hh);
        let two_v = fp_add(v, v);
        let x3 = fp_sub(fp_sub(fp_sq(r), hhh), two_v);
        let y3 = fp_sub(fp_mul(r, fp_sub(v, x3)), fp_mul(s1, hhh));
        let z3 = fp_mul(h, fp_mul(self.z, other.z));
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn to_affine(self) -> Option<([u64; 4], [u64; 4])> {
        if self.is_infinity() {
            return None;
        }
        let z_inv = fp_inv(self.z);
        let z_inv2 = fp_sq(z_inv);
        let z_inv3 = fp_mul(z_inv2, z_inv);
        let x = fp_from_mont(fp_mul(self.x, z_inv2));
        let y = fp_from_mont(fp_mul(self.y, z_inv3));
        Some((x, y))
    }
}

fn scalar_mul(point: &JacobianPoint, scalar: [u64; 4]) -> JacobianPoint {
    let mut acc = JacobianPoint::infinity();
    let mut addend = *point;
    for limb in scalar {
        for bit in 0..64 {
            if (limb >> bit) & 1 == 1 {
                acc = acc.add(&addend);
            }
            addend = addend.double();
        }
    }
    acc
}

fn base_point_mul(scalar: [u64; 4]) -> Option<([u64; 4], [u64; 4])> {
    let g = JacobianPoint::from_affine(GX, GY);
    scalar_mul(&g, scalar).to_affine()
}

// ── Byte conversions ─────────────────────────────────────────────────────────

fn from_be_bytes(bytes: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_be_bytes(bytes[24..32].try_into().expect("8 bytes")),
        u64::from_be_bytes(bytes[16..24].try_into().expect("8 bytes")),
        u64::from_be_bytes(bytes[8..16].try_into().expect("8 bytes")),
        u64::from_be_bytes(bytes[0..8].try_into().expect("8 bytes")),
    ]
}

fn to_be_bytes(limbs: [u64; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&limbs[3].to_be_bytes());
    out[8..16].copy_from_slice(&limbs[2].to_be_bytes());
    out[16..24].copy_from_slice(&limbs[1].to_be_bytes());
    out[24..32].copy_from_slice(&limbs[0].to_be_bytes());
    out
}

fn reduce_mod_n(value: [u64; 4]) -> [u64; 4] {
    if cmp_u256(value, N) >= 0 {
        sub_raw(value, N).0
    } else {
        value
    }
}

// ── HMAC-SHA256 & RFC 6979 deterministic ECDSA-P256-SHA256 ───────────────────

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() <= 64 {
        block[..key.len()].copy_from_slice(key);
    } else {
        let digest = Sha256::digest(key);
        block[..32].copy_from_slice(&digest);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block[i];
        opad[i] ^= block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    for part in parts {
        inner.update(part);
    }
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Signs `message` with NIST P-256 private scalar `d` using RFC 6979 SHA-256,
/// returning raw 64-byte `R || S` (big-endian, JWS ES256 format).
fn sign_p256_sha256(d: [u64; 4], message: &[u8]) -> [u8; 64] {
    let h1: [u8; 32] = Sha256::digest(message).into();
    let h1_int = reduce_mod_n(from_be_bytes(&h1));
    let h1_octets = to_be_bytes(h1_int);
    let x_octets = to_be_bytes(d);

    let mut v = [0x01u8; 32];
    let mut k = [0x00u8; 32];

    k = hmac_sha256(&k, &[&v, &[0x00], &x_octets, &h1_octets]);
    v = hmac_sha256(&k, &[&v]);
    k = hmac_sha256(&k, &[&v, &[0x01], &x_octets, &h1_octets]);
    v = hmac_sha256(&k, &[&v]);

    loop {
        v = hmac_sha256(&k, &[&v]);
        let candidate = from_be_bytes(&v);
        if candidate != ZERO
            && cmp_u256(candidate, N) < 0
            && let Some((rx, _)) = base_point_mul(candidate)
        {
            let r = reduce_mod_n(rx);
            if r != ZERO {
                let k_inv = fn_inv(candidate);
                let rd = fn_mul(r, d);
                let s = fn_mul(k_inv, fn_add(h1_int, rd));
                if s != ZERO {
                    let mut sig = [0u8; 64];
                    sig[..32].copy_from_slice(&to_be_bytes(r));
                    sig[32..].copy_from_slice(&to_be_bytes(s));
                    return sig;
                }
            }
        }
        k = hmac_sha256(&k, &[&v, &[0x00]]);
        v = hmac_sha256(&k, &[&v]);
    }
}

// ── Public JWK & DPoP API ────────────────────────────────────────────────────

/// Exportable EC P-256 JWK matching Pi's `auth.json` (`dpopKey`) schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DpopJwk {
    pub(crate) kty: String,
    pub(crate) crv: String,
    pub(crate) x: String,
    pub(crate) y: String,
    pub(crate) d: String,
}

impl DpopJwk {
    /// Generates a fresh random NIST P-256 keypair.
    pub(crate) fn generate() -> Self {
        let mut counter: u64 = 0;
        loop {
            let mut hasher = Sha256::new();
            for _ in 0..4 {
                hasher.update(uuid::Uuid::new_v4().as_bytes());
            }
            hasher.update(counter.to_le_bytes());
            counter = counter.wrapping_add(1);
            let bytes: [u8; 32] = hasher.finalize().into();
            let d = from_be_bytes(&bytes);
            if d == ZERO || cmp_u256(d, N) >= 0 {
                continue;
            }
            let Some((x, y)) = base_point_mul(d) else {
                continue;
            };
            return Self {
                kty: "EC".into(),
                crv: "P-256".into(),
                x: URL_SAFE_NO_PAD.encode(to_be_bytes(x)),
                y: URL_SAFE_NO_PAD.encode(to_be_bytes(y)),
                d: URL_SAFE_NO_PAD.encode(to_be_bytes(d)),
            };
        }
    }

    /// Validates that the JWK is a well-formed P-256 private key whose public
    /// point `(x, y)` matches `d * G`.
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.kty != "EC" || self.crv != "P-256" {
            return Err("DPoP key must be an EC P-256 JWK");
        }
        let d = decode_coord(&self.d)?;
        let x = decode_coord(&self.x)?;
        let y = decode_coord(&self.y)?;
        if d == ZERO || cmp_u256(d, N) >= 0 {
            return Err("DPoP private scalar is out of range");
        }
        if cmp_u256(x, P) >= 0 || cmp_u256(y, P) >= 0 {
            return Err("DPoP public coordinates are out of range");
        }
        let (expected_x, expected_y) = base_point_mul(d).ok_or("DPoP key point at infinity")?;
        if expected_x != x || expected_y != y {
            return Err("DPoP public key does not match private key");
        }
        Ok(())
    }

    /// Builds a signed RFC 9449 DPoP proof JWT (`typ: "dpop+jwt"`, `alg: "ES256"`).
    pub(crate) fn create_proof(
        &self,
        htm: &str,
        htu: &str,
        jti: &str,
        iat: i64,
        nonce: Option<&str>,
    ) -> Result<String, &'static str> {
        self.validate()?;
        let d = decode_coord(&self.d)?;

        #[derive(Serialize)]
        struct PublicJwk<'a> {
            kty: &'a str,
            crv: &'a str,
            x: &'a str,
            y: &'a str,
        }

        #[derive(Serialize)]
        struct Header<'a> {
            typ: &'static str,
            alg: &'static str,
            jwk: PublicJwk<'a>,
        }

        #[derive(Serialize)]
        struct Payload<'a> {
            jti: &'a str,
            htm: &'a str,
            htu: &'a str,
            iat: i64,
            #[serde(skip_serializing_if = "Option::is_none")]
            nonce: Option<&'a str>,
        }

        let header = Header {
            typ: "dpop+jwt",
            alg: "ES256",
            jwk: PublicJwk {
                kty: &self.kty,
                crv: &self.crv,
                x: &self.x,
                y: &self.y,
            },
        };
        let payload = Payload {
            jti,
            htm,
            htu,
            iat,
            nonce: nonce.filter(|value| !value.is_empty()),
        };

        let header_json = serde_json::to_vec(&header).map_err(|_| "encode DPoP header")?;
        let payload_json = serde_json::to_vec(&payload).map_err(|_| "encode DPoP payload")?;
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header_json),
            URL_SAFE_NO_PAD.encode(payload_json)
        );
        let sig = sign_p256_sha256(d, signing_input.as_bytes());
        Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
    }
}

fn decode_coord(encoded: &str) -> Result<[u64; 4], &'static str> {
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| "invalid base64url in DPoP JWK")?;
    let fixed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "DPoP JWK coordinate must be 32 bytes")?;
    Ok(from_be_bytes(&fixed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_bytes32(hex: &str) -> [u8; 32] {
        assert_eq!(hex.len(), 64);
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    fn bytes_to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02X}")).collect()
    }

    fn verify_p256_sha256(qx: [u64; 4], qy: [u64; 4], message: &[u8], sig: &[u8; 64]) -> bool {
        let r = from_be_bytes(sig[..32].try_into().unwrap());
        let s = from_be_bytes(sig[32..].try_into().unwrap());
        if r == ZERO || cmp_u256(r, N) >= 0 || s == ZERO || cmp_u256(s, N) >= 0 {
            return false;
        }
        let h1: [u8; 32] = Sha256::digest(message).into();
        let z = reduce_mod_n(from_be_bytes(&h1));
        let w = fn_inv(s);
        let u1 = fn_mul(z, w);
        let u2 = fn_mul(r, w);
        let g = JacobianPoint::from_affine(GX, GY);
        let q = JacobianPoint::from_affine(qx, qy);
        let pt = scalar_mul(&g, u1).add(&scalar_mul(&q, u2));
        let Some((x, _)) = pt.to_affine() else {
            return false;
        };
        reduce_mod_n(x) == r
    }

    /// Official RFC 6979 Appendix A.2.5 (ECDSA, 256 Bits — NIST P-256, SHA-256).
    #[test]
    fn matches_rfc_6979_p256_sha256_test_vectors() {
        let d = from_be_bytes(&hex_to_bytes32(
            "C9AFA9D845BA75166B5C215767B1D6934E50C3DB36E89B127B8A622B120F6721",
        ));
        let expected_ux = from_be_bytes(&hex_to_bytes32(
            "60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6",
        ));
        let expected_uy = from_be_bytes(&hex_to_bytes32(
            "7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299",
        ));
        assert_eq!(base_point_mul(d), Some((expected_ux, expected_uy)));

        let sig_sample = sign_p256_sha256(d, b"sample");
        assert_eq!(
            bytes_to_hex(&sig_sample[..32]),
            "EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716"
        );
        assert_eq!(
            bytes_to_hex(&sig_sample[32..]),
            "F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8"
        );
        assert!(verify_p256_sha256(
            expected_ux,
            expected_uy,
            b"sample",
            &sig_sample
        ));

        let sig_test = sign_p256_sha256(d, b"test");
        assert_eq!(
            bytes_to_hex(&sig_test[..32]),
            "F1ABB023518351CD71D881567B1EA663ED3EFCF6C5132B354F28D3B0B7D38367"
        );
        assert_eq!(
            bytes_to_hex(&sig_test[32..]),
            "019F4113742A2B14BD25926B49C649155F267E60D3814B4C0CC84250E46F0083"
        );
        assert!(verify_p256_sha256(
            expected_ux,
            expected_uy,
            b"test",
            &sig_test
        ));
    }

    #[test]
    fn generates_valid_jwk_and_verifiable_dpop_proof() {
        let jwk = DpopJwk::generate();
        jwk.validate().expect("generated JWK must validate");
        let proof = jwk
            .create_proof(
                "POST",
                "https://oauth2.googleapis.com/token",
                "test-jti-123",
                1_796_876_000,
                Some("server-nonce"),
            )
            .expect("create proof");
        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["typ"], "dpop+jwt");
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["jwk"]["kty"], "EC");
        assert_eq!(header["jwk"]["crv"], "P-256");
        assert!(header["jwk"].get("d").is_none());

        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(payload["htm"], "POST");
        assert_eq!(payload["htu"], "https://oauth2.googleapis.com/token");
        assert_eq!(payload["jti"], "test-jti-123");
        assert_eq!(payload["iat"], 1_796_876_000);
        assert_eq!(payload["nonce"], "server-nonce");

        let sig_bytes: [u8; 64] = URL_SAFE_NO_PAD
            .decode(parts[2])
            .unwrap()
            .try_into()
            .unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        assert!(verify_p256_sha256(
            decode_coord(&jwk.x).unwrap(),
            decode_coord(&jwk.y).unwrap(),
            signing_input.as_bytes(),
            &sig_bytes,
        ));
    }

    #[test]
    fn rejects_mismatched_public_key_in_jwk() {
        let mut jwk = DpopJwk::generate();
        let mut x_bytes = URL_SAFE_NO_PAD.decode(&jwk.x).unwrap();
        x_bytes[0] ^= 0x01;
        jwk.x = URL_SAFE_NO_PAD.encode(x_bytes);
        assert!(jwk.validate().is_err());
    }
}
