//! Per-device X25519 keys and sealed boxes. The coordinator relays sealed
//! secrets it cannot read; only the worker that requested them can open them.

use anyhow::{Context, Result, anyhow};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use crypto_box::{PublicKey, SecretKey, aead::OsRng};
use std::collections::BTreeMap;

pub fn generate_keypair() -> (String, String) {
    let sk = SecretKey::generate(&mut OsRng);
    let pk = sk.public_key();
    (B64.encode(sk.to_bytes()), B64.encode(pk.as_bytes()))
}

fn public_key(b64: &str) -> Result<PublicKey> {
    let bytes: [u8; 32] = B64.decode(b64).context("bad public key")?.try_into().map_err(|_| anyhow!("public key must be 32 bytes"))?;
    Ok(PublicKey::from(bytes))
}

fn secret_key(b64: &str) -> Result<SecretKey> {
    let bytes: [u8; 32] = B64.decode(b64).context("bad secret key")?.try_into().map_err(|_| anyhow!("secret key must be 32 bytes"))?;
    Ok(SecretKey::from(bytes))
}

/// Seal a name → value map for one recipient.
pub fn seal(values: &BTreeMap<String, String>, recipient_pk: &str) -> Result<String> {
    let pk = public_key(recipient_pk)?;
    let msg = serde_json::to_vec(values)?;
    let ct = pk.seal(&mut OsRng, &msg).map_err(|_| anyhow!("seal failed"))?;
    Ok(B64.encode(ct))
}

pub fn open(sealed: &str, my_sk: &str) -> Result<BTreeMap<String, String>> {
    let sk = secret_key(my_sk)?;
    let ct = B64.decode(sealed).context("bad sealed box")?;
    let msg = sk.unseal(&ct).map_err(|_| anyhow!("cannot open sealed secrets (wrong key or tampered)"))?;
    Ok(serde_json::from_slice(&msg)?)
}

/// Parse a simple `.env` file: KEY=VALUE lines, `#` comments, optional quotes.
pub fn parse_env(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = v.strip_prefix('"').and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                .unwrap_or(v);
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

/// Pick only the requested names (never send the whole file).
pub fn select(all: &BTreeMap<String, String>, names: &[String]) -> (BTreeMap<String, String>, Vec<String>) {
    let mut found = BTreeMap::new();
    let mut missing = Vec::new();
    for n in names {
        match all.get(n) {
            Some(v) => {
                found.insert(n.clone(), v.clone());
            }
            None => missing.push(n.clone()),
        }
    }
    (found, missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_round_trip() {
        let (sk, pk) = generate_keypair();
        let mut m = BTreeMap::new();
        m.insert("DATABASE_URL".to_string(), "postgres://x".to_string());
        let sealed = seal(&m, &pk).unwrap();
        assert!(!sealed.contains("postgres"));
        assert_eq!(open(&sealed, &sk).unwrap(), m);
    }

    #[test]
    fn wrong_key_cannot_open() {
        let (_, pk) = generate_keypair();
        let (other_sk, _) = generate_keypair();
        let sealed = seal(&BTreeMap::from([("A".into(), "1".into())]), &pk).unwrap();
        assert!(open(&sealed, &other_sk).is_err());
    }

    #[test]
    fn tampered_box_rejected() {
        let (sk, pk) = generate_keypair();
        let sealed = seal(&BTreeMap::from([("A".into(), "1".into())]), &pk).unwrap();
        let mut bytes = B64.decode(&sealed).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert!(open(&B64.encode(bytes), &sk).is_err());
    }

    #[test]
    fn parses_env_files() {
        let m = parse_env("# c\nA=1\nexport B=\"two words\"\nC='x=y'\n\nbad line\n");
        assert_eq!(m.get("A").unwrap(), "1");
        assert_eq!(m.get("B").unwrap(), "two words");
        assert_eq!(m.get("C").unwrap(), "x=y");
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn selects_only_requested_names() {
        let all = parse_env("A=1\nB=2\nC=3");
        let (found, missing) = select(&all, &["A".into(), "Z".into()]);
        assert_eq!(found.len(), 1);
        assert_eq!(missing, vec!["Z".to_string()]);
    }
}
