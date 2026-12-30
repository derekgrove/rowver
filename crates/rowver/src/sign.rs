//! Ed25519 header signing and strict RFC 8032 verification (docs/FORMAT.md §9).

use crate::json::canonical_object;
use crate::rvr::{digest, hex};
use crate::{invalid, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde_json::{json, Value};

/// Computes the SHA-256 digest signed by `signature`: canonical JSON of `rowver`, `data`,
/// `made`, and `derived`.
pub(crate) fn signed_digest(header: &Value) -> Result<String> {
    let members = header.as_object().into_iter().flatten();
    let signed =
        members.filter(|(key, _)| ["rowver", "data", "made", "derived"].contains(&key.as_str()));
    Ok(digest(canonical_object(signed)?.as_bytes()))
}

/// Returns the Ed25519 public key for `secret` as 64 lowercase hexadecimal characters.
pub fn public_key(secret: &[u8; 32]) -> String {
    hex(SigningKey::from_bytes(secret).verifying_key().as_bytes())
}

/// Signs `header` with `secret`, placing the `signature` object at the end of the header.
pub fn sign(header: &mut Value, secret: &[u8; 32]) -> Result<()> {
    let key = SigningKey::from_bytes(secret);
    let sum = signed_digest(header)?;
    let root = header
        .as_object_mut()
        .ok_or_else(|| invalid("Header must be a JSON object"))?;
    let signature = key.sign(&bytes::<32>(&sum)?);
    root.shift_remove("signature");
    root.insert(
        "signature".into(),
        json!({"ed25519": hex(&signature.to_bytes()), "key": hex(key.verifying_key().as_bytes()), "sha256": sum}),
    );
    Ok(())
}

/// Verifies `header`'s Ed25519 signature if present, returning the signer's hex public key.
/// Returns `Ok(None)` for unsigned headers and an error if the signature is malformed or invalid.
pub(crate) fn verify(header: &Value) -> Result<Option<String>> {
    let Some(signature) = header.get("signature") else {
        return Ok(None);
    };
    let field = |name: &str| {
        signature.get(name).and_then(Value::as_str).ok_or_else(|| {
            invalid(format!(
                "signature.{name} is missing, or not text: the signature cannot be checked (docs/FORMAT.md §9)"
            ))
        })
    };
    let fields = signature
        .as_object()
        .map(|s| s.keys().map(String::as_str).collect::<Vec<_>>());
    if fields
        .is_none_or(|f| f.len() != 3 || !f.iter().all(|k| ["ed25519", "key", "sha256"].contains(k)))
    {
        return Err(invalid(
            "signature must contain exactly `ed25519`, `key`, and `sha256` (docs/FORMAT.md §9): re-press the study",
        ));
    }
    let (key, sum) = (field("key")?, field("sha256")?);
    let hex = |name: &str, n: usize| {
        invalid(format!("signature.{name} must be {n} lowercase hexadecimal characters (docs/FORMAT.md §9): re-press the study"))
    };
    let sum_bytes = bytes::<32>(sum).map_err(|_| hex("sha256", 64))?;
    if signed_digest(header)? != sum {
        return Err(invalid(format!(
            "header changed after signing (signature.sha256 mismatch): {}",
            crate::rvr::MEND
        )));
    }
    let key_bytes = bytes::<32>(key).map_err(|_| hex("key", 64))?;
    let signed = bytes::<64>(field("ed25519")?).map_err(|_| hex("ed25519", 128))?;
    // Canonical RFC 8032 validation: reject non-canonical point encodings or unreduced S.
    let (mut r, s) = ([0; 32], &signed[32..]);
    r.copy_from_slice(&signed[..32]);
    if !encoded(&key_bytes) {
        return Err(invalid("signature.key is not a canonical Ed25519 public key encoding (y >= p) (docs/FORMAT.md §9): re-press the study"));
    }
    if !encoded(&r) {
        return Err(invalid("signature.ed25519 R is not a canonical encoding (y >= p) (docs/FORMAT.md §9): re-press the study"));
    }
    if !below(s, &ORDER) {
        return Err(invalid("signature.ed25519 S is not below group order L (docs/FORMAT.md §9): re-press the study"));
    }
    let public = VerifyingKey::from_bytes(&key_bytes).map_err(|_| {
        invalid(
            "signature.key is not a valid Ed25519 public key (docs/FORMAT.md §9): re-press the study",
        )
    })?;
    if public.is_weak() {
        return Err(invalid("signature.key is a weak low-order Ed25519 public key (docs/FORMAT.md §9): re-press the study"));
    }
    let value = Signature::from_bytes(&signed);
    public.verify_strict(&sum_bytes, &value).map_err(|_| {
        invalid("signature.ed25519 failed strict RFC 8032 verification against signature.key (docs/FORMAT.md §9): header modified after signing or signed by a different key; re-press the study")
    })?;
    Ok(Some(key.to_owned()))
}

/// Field prime p = 2^255 - 19 and subgroup order L = 2^252 + 27742317777372353535851937790883648493 (little-endian).
const PRIME: [u8; 32] = [
    0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
];
const ORDER: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

/// Returns whether little-endian unsigned integer `a` is strictly less than `b`.
fn below(a: &[u8], b: &[u8]) -> bool {
    a.iter().rev().cmp(b.iter().rev()) == std::cmp::Ordering::Less
}

/// Returns whether an Ed25519 compressed point has canonical y-coordinate (`y < p`).
fn encoded(point: &[u8; 32]) -> bool {
    let mut y = *point;
    y[31] &= 0x7f;
    below(&y, &PRIME)
}

/// Decodes exactly `N` bytes from `2 * N` lowercase hexadecimal characters.
pub fn bytes<const N: usize>(text: &str) -> Result<[u8; N]> {
    let wrong = || {
        invalid(format!(
            "Expected {} lowercase hexadecimal characters",
            2 * N
        ))
    };
    if !crate::study::hex(text, 2 * N) {
        return Err(wrong());
    }
    let mut out = [0; N];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * index..2 * index + 2], 16).map_err(|_| wrong())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // FORMAT 9, 11
    #[test]
    fn a_signature_holds_until_the_header_changes() {
        let mut header =
            json!({"rowver": 15, "data": {"rows": 1}, "made": {"study": "s"}, "tool": {}});
        assert_eq!(verify(&header).unwrap(), None);
        sign(&mut header, &[7; 32]).unwrap();
        assert_eq!(verify(&header).unwrap(), Some(public_key(&[7; 32])));
        header["tool"]["note"] = "tool keys are outside it".into();
        assert!(verify(&header).is_ok());
        header["made"]["study"] = "t".into();
        assert!(verify(&header).is_err());
        sign(&mut header, &[7; 32]).unwrap();
        let other = public_key(&[8; 32]);
        header["signature"]["key"] = other.into();
        assert!(verify(&header).is_err());
    }
}
