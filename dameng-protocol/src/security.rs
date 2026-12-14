//! Encrypted-login cryptography: DH key exchange + DES-CFB credential
//! encryption.
//!
//! Reverse-engineered from the official Go driver (go-dm 8.1.5.88
//! security/zzd.go, zze.go, a.go:789-791) and verified live 2026-12-14
//! against a DM 8.1.2.128 server: the server completes the 512-bit DH
//! exchange and accepts DES-CFB encrypted credentials even with
//! `ENABLE_ENCRYPT=0` — the login "shake" is independent of the SSL
//! communication-tunnel setting.
//!
//! Flow (loginEncrypt=1, the official default):
//! 1. client draws x ∈ [1, p), sends Y = g^x mod p (64-byte BE) in the
//!    STARTUP payload (this is what the 64-byte "encryption key" field is);
//! 2. the server answers with its own 64-byte public key in the
//!    STARTUP_RESPONSE payload tail;
//! 3. session key = serverY^x mod p, minimal big-endian bytes; the DES key
//!    is the first 8 bytes (zze.go:49 `des.NewCipher(key[:8])`);
//! 4. credentials are DES-CFB encrypted with the fixed IV
//!    `{0x20,0x21,0x23,0x24,0x25,0x26,0x27,0x28}` (zzd.go:40 — 0x22 is
//!    deliberately absent), a fresh IV per string (zze.go:81-83), no
//!    padding (stream cipher — ciphertext length equals plaintext length).

use num_bigint::BigUint;
use num_traits::{One, Zero};

/// 512-bit DH prime (zzd.go:38).
const DH_P_HEX: &str = "C009D877BAF5FAF416B7F778E6115DCB90D65217DCC2F08A9DFCB5A192C593EBAB02929266B8DBFC2021039FDBD4B7FDE2B996E00008F57AE6EFB4ED3F17B6D3";
/// Generator (zzd.go:39).
const DH_G: u64 = 5;
/// Wire length of the public key (zzd.go:13 DH_KEY_LENGTH).
const DH_KEY_LEN: usize = 64;
/// Fixed credential-encryption IV (zzd.go:40; 0x22 skipped in the original).
const CRED_IV: [u8; 8] = [0x20, 0x21, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28];

#[derive(Debug, Clone)]
pub struct DhKeyPair {
    /// Private exponent x (kept for the session-key computation).
    pub private: BigUint,
    /// 64-byte big-endian public key Y = g^x mod p.
    pub public: [u8; DH_KEY_LEN],
}

/// Draw a DH keypair: x uniform in [1, p), Y = g^x mod p.
pub fn new_client_keypair() -> Result<DhKeyPair, crate::error::Error> {
    let p = BigUint::parse_bytes(DH_P_HEX.as_bytes(), 16)
        .ok_or_else(|| crate::error::Error::DecodeError("invalid DH prime constant".into()))?;

    // 0 < x < p (zza.go:44): 512 random bits reduced mod p. The residual
    // bias from one reduction is irrelevant for a handshake secret.
    let mut raw = [0u8; 64];
    getrandom::getrandom(&mut raw)
        .map_err(|e| crate::error::Error::LobStreamError(format!("rng: {e}")))?;
    let mut x = BigUint::from_bytes_be(&raw) % &p;
    if x.is_zero() {
        x = BigUint::one();
    }

    let y = BigUint::from(DH_G).modpow(&x, &p);
    let y_bytes = y.to_bytes_be();
    debug_assert!(y_bytes.len() <= DH_KEY_LEN);

    let mut public = [0u8; DH_KEY_LEN];
    public[DH_KEY_LEN - y_bytes.len()..].copy_from_slice(&y_bytes);

    Ok(DhKeyPair { private: x, public })
}

/// Session key = serverY^x mod p, minimal big-endian bytes
/// (zzd.go:57-65 `ComputeSessionKey` / `Bn2Bytes(·, 0)`).
pub fn compute_session_key(
    server_public: &[u8],
    private: &BigUint,
) -> Result<Vec<u8>, crate::error::Error> {
    let server_y = BigUint::from_bytes_be(server_public);
    let shared = server_y.modpow(private, &BigUint::parse_bytes(DH_P_HEX.as_bytes(), 16).unwrap());
    Ok(shared.to_bytes_be())
}

/// DES-CFB (full-block feedback, CFB-64) with the fixed credential IV.
/// Stream semantics: output length equals input length; a fresh IV per
/// call mirrors zze.go:81-83 (the cipher is re-initialized every message).
pub fn des_cfb_encrypt(key8: &[u8], data: &[u8]) -> Vec<u8> {
    use des::cipher::{BlockEncrypt, KeyInit};
    use des::Des;

    let block = des::cipher::generic_array::GenericArray::from_slice(key8);
    let cipher = Des::new(block);

    let mut out = Vec::with_capacity(data.len());
    let mut iv = CRED_IV;
    for chunk in data.chunks(8) {
        let mut ks = des::cipher::generic_array::GenericArray::clone_from_slice(&iv);
        cipher.encrypt_block(&mut ks);
        for (i, b) in chunk.iter().enumerate() {
            out.push(b ^ ks[i]);
        }
        // feedback = the ciphertext just emitted, left-aligned in the block
        iv = [0u8; 8];
        iv[..chunk.len()].copy_from_slice(&out[out.len() - chunk.len()..]);
    }
    out
}

/// First 8 bytes of the session key = DES key (zze.go:49).
pub fn des_key(session_key: &[u8]) -> [u8; 8] {
    let mut key = [0u8; 8];
    let n = session_key.len().min(8);
    key[..n].copy_from_slice(&session_key[..n]);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypair_shape_and_roundtrip() {
        let kp = new_client_keypair().unwrap();
        // public key is 64 bytes; almost surely nonzero in the first byte
        assert!(kp.public.iter().any(|b| *b != 0));
        // determinism: same x → same Y
        let y = BigUint::from(DH_G).modpow(&kp.private, &BigUint::parse_bytes(DH_P_HEX.as_bytes(), 16).unwrap());
        assert_eq!(y.to_bytes_be(), kp.public.to_vec());
        // two draws must differ
        let kp2 = new_client_keypair().unwrap();
        assert!(kp.public != kp2.public || kp.private != kp2.private);
    }

    #[test]
    fn session_key_matches_both_sides() {
        // simulate the server side: server draws its own pair and derives
        // the same shared secret from the client's public key
        let client = new_client_keypair().unwrap();
        let server = new_client_keypair().unwrap();
        let p = BigUint::parse_bytes(DH_P_HEX.as_bytes(), 16).unwrap();

        let k_client = compute_session_key(&server.public, &client.private).unwrap();
        let server_y = BigUint::from_bytes_be(&client.public);
        let k_server = server_y.modpow(&server.private, &p).to_bytes_be();
        assert_eq!(k_client, k_server);
    }

    #[test]
    fn des_cfb_roundtrip_and_iv_freshness() {
        let key = [0x11u8; 8];
        let data = b"SYSDBA";
        let ct = des_cfb_encrypt(&key, data);
        assert_eq!(ct.len(), data.len(), "CFB is a stream mode: no padding");
        assert_ne!(ct, data.to_vec());
        // decrypting with the same key+IV recovers the plaintext
        let back = des_cfb_decrypt(&key, &ct);
        assert_eq!(back, data.to_vec());
        // a fresh IV per call means the same plaintext encrypts
        // deterministically (fixed IV), but cross-call IV chaining must not
        // leak: encrypting twice gives identical output (IV reset semantics)
        let ct2 = des_cfb_encrypt(&key, data);
        assert_eq!(ct, ct2);
    }

    /// Mirror of the encrypt path for the roundtrip test.
    fn des_cfb_decrypt(key8: &[u8], data: &[u8]) -> Vec<u8> {
        use des::cipher::{BlockEncrypt, KeyInit};
        use des::Des;

        let block = des::cipher::generic_array::GenericArray::from_slice(key8);
        let cipher = Des::new(block);

        let mut out = Vec::with_capacity(data.len());
        let mut iv = CRED_IV;
        for chunk in data.chunks(8) {
            let mut ks = des::cipher::generic_array::GenericArray::clone_from_slice(&iv);
            cipher.encrypt_block(&mut ks);
            let mut fb = [0u8; 8];
            for (i, b) in chunk.iter().enumerate() {
                fb[i] = *b;
                out.push(b ^ ks[i]);
            }
            iv = fb;
        }
        out
    }

    #[test]
    fn session_key_matches_official_vector() {
        // Full handshake captured from go-dm 8.1.5.88 against DM 8.1.2.128
        // (instrumented ComputeSessionKey, 2026-12-14): the Rust derivation
        // must reproduce the official session key byte-for-byte.
        let x = BigUint::from_bytes_be(&hex_bytes("3d4a7512a2d2e5cd3a79c6e09612e7d45f6c7f60e9af3aa9fe433a8c88b286cf2e5ec75c86f7394a851c6484fd08e9244427fe251ab0c8a2c83d9da263d93acf"));
        let server_y = hex_bytes("590a274d0c4117e2cc8a2e9f166b846393c692b154a56e10578b121dbb1662dcf7ce5500e4701e6dc96bd7d26266d0fd4ac9804935a917471c47666e0c69a472");
        let sk = compute_session_key(&server_y, &x).unwrap();
        assert_eq!(
            sk,
            hex_bytes("a4f9afd79720c2ef6a53561ea39b613a62db8ac207637757027c1f400a48e8c4bc7bcf44874c3084cfd652b63a5f721acb21eb3ad487b122ee4429cf5b31a780")
        );
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Cross-checked against Python cryptography: DES-CFB(key=sessionKey[0..8],
    /// IV=fixed) over "SYSDBA" using the captured official handshake vector.
    #[test]
    fn des_cfb_matches_openssl() {
        let key = hex_bytes("a4f9afd79720c2ef");
        let ct = des_cfb_encrypt(&key, b"SYSDBA");
        assert_eq!(ct, hex_bytes("61602256e854"));
    }

    #[test]
    fn multi_block_stream_chains() {
        let key = [0x2au8; 8];
        let data = [0xABu8; 20]; // spans 3 CFB blocks
        let ct = des_cfb_encrypt(&key, &data);
        let back = des_cfb_decrypt(&key, &ct);
        assert_eq!(back, data.to_vec());
    }
}
