//! DPoP proofs (RFC 9449) for a token endpoint that binds refresh tokens to a
//! device key.
//!
//! Keys are ES256 (P-256) pairs generated on this machine, one per sign-in.
//! The private key is persisted as a PKCS#8 document inside the credential it
//! binds, and never leaves that file. Signatures are the raw `r || s` form
//! JWS requires (ring's `FIXED` encoding), not DER.

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};

/// A signing key and the PKCS#8 document it was loaded from.
pub struct DpopKey {
    pair: EcdsaKeyPair,
    pkcs8: String,
}

impl std::fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DpopKey")
            .field("jwk", &self.public_jwk())
            .finish_non_exhaustive()
    }
}

/// Claims of one proof (RFC 9449 section 4.2).
pub struct ProofClaims<'a> {
    pub htm: &'a str,
    pub htu: &'a str,
    pub jti: &'a str,
    pub nonce: Option<&'a str>,
    /// Hash of the access token a resource request presents (RFC 9449 section 4.2).
    pub ath: Option<&'a str>,
    pub iat: i64,
}

/// The `ath` claim for `token`: base64url SHA-256 of its ASCII bytes.
pub fn access_token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

/// The `htu` claim for `url`: the URL without query or fragment.
pub fn htu(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut url) => {
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => url.to_string(),
    }
}

impl DpopKey {
    /// A fresh P-256 key.
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let document = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow!("could not generate a DPoP key"))?;
        Self::from_pkcs8(&URL_SAFE_NO_PAD.encode(document.as_ref()))
    }

    /// Load a key persisted with [`DpopKey::pkcs8`].
    pub fn from_pkcs8(encoded: &str) -> Result<Self> {
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .context("stored DPoP key is not base64url")?;
        let pair = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &bytes,
            &SystemRandom::new(),
        )
        .map_err(|error| anyhow!("stored DPoP key is not a P-256 key: {error}"))?;
        Ok(Self {
            pair,
            pkcs8: encoded.trim().to_string(),
        })
    }

    /// The private key as stored: base64url PKCS#8.
    pub fn pkcs8(&self) -> &str {
        &self.pkcs8
    }

    /// The public half as sent in a proof header: exactly `kty`, `crv`, `x`, `y`.
    pub fn public_jwk(&self) -> Value {
        let point = self.pair.public_key().as_ref();
        // Uncompressed SEC1: 0x04 || X (32) || Y (32).
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        })
    }

    /// A compact `dpop+jwt` proof.
    pub fn proof(&self, claims: &ProofClaims<'_>) -> Result<String> {
        let header = json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": self.public_jwk() });
        let mut payload = json!({
            "jti": claims.jti,
            "htm": claims.htm,
            "htu": claims.htu,
            "iat": claims.iat,
        });
        if let Some(nonce) = claims.nonce {
            payload["nonce"] = json!(nonce);
        }
        if let Some(ath) = claims.ath {
            payload["ath"] = json!(ath);
        }
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?)
        );
        let signature = self
            .pair
            .sign(&SystemRandom::new(), input.as_bytes())
            .map_err(|_| anyhow!("could not sign a DPoP proof"))?;
        Ok(format!(
            "{input}.{}",
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        ))
    }
}

/// Random base64url text of `bytes` bytes, for state, nonces and `jti`s.
pub fn random_token(bytes: usize) -> Result<String> {
    let mut buffer = vec![0_u8; bytes];
    SystemRandom::new()
        .fill(&mut buffer)
        .map_err(|_| anyhow!("system random source failed"))?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

/// A verified proof's header and claims. Test support: checks a proof as the
/// token endpoint does, with the key the proof's own header names.
#[cfg(any(test, feature = "test-support"))]
pub fn verify_proof(proof: &str) -> Result<(Value, Value)> {
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    let mut parts = proof.split('.');
    let (Some(header), Some(claims), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!("a proof has three segments");
    };
    let decoded_header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header)?)?;
    let decoded_claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims)?)?;
    let jwk = &decoded_header["jwk"];
    anyhow::ensure!(
        jwk["kty"] == "EC" && jwk["crv"] == "P-256",
        "not a P-256 jwk"
    );
    let mut point = vec![4_u8];
    point.extend(URL_SAFE_NO_PAD.decode(jwk["x"].as_str().context("x")?)?);
    point.extend(URL_SAFE_NO_PAD.decode(jwk["y"].as_str().context("y")?)?);
    let signature = URL_SAFE_NO_PAD.decode(signature)?;
    anyhow::ensure!(signature.len() == 64, "signature is not raw r || s");
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &point)
        .verify(format!("{header}.{claims}").as_bytes(), &signature)
        .map_err(|_| anyhow!("signature does not verify"))?;
    Ok((decoded_header, decoded_claims))
}
