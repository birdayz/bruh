//! Local RFC 6238 TOTP generation (plain base32, `otpauth://`, and `steam://`).

use anyhow::{Result, anyhow, bail};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sha2::{Sha256, Sha512};
use url::Url;
use zeroize::Zeroizing;

const STEAM_ALPHABET: &[u8; 26] = b"23456789BCDFGHJKMNPQRTVWXY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Algorithm {
    Sha1,
    Sha256,
    Sha512,
}

#[derive(Debug, Clone)]
struct TotpSpec {
    secret: Zeroizing<Vec<u8>>,
    algorithm: Algorithm,
    digits: u32,
    period: u64,
    steam: bool,
}

/// Generate a TOTP code for `source` at Unix timestamp `now_unix_secs`.
pub fn generate_totp(source: &str, now_unix_secs: u64) -> Result<Zeroizing<String>> {
    let spec = parse_totp_source(source)?;
    compute_totp(&spec, now_unix_secs)
}

fn parse_totp_source(raw: &str) -> Result<TotpSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("TOTP seed is empty");
    }

    if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "steam://") {
        let secret = decode_base32(rest)?;
        return Ok(TotpSpec {
            secret,
            algorithm: Algorithm::Sha1,
            digits: 5,
            period: 30,
            steam: true,
        });
    }

    if trimmed.to_ascii_lowercase().starts_with("otpauth://") {
        let parsed = Url::parse(trimmed).map_err(|_| anyhow!("invalid otpauth URI"))?;
        if !parsed.scheme().eq_ignore_ascii_case("otpauth") {
            bail!("unexpected URI scheme for TOTP");
        }
        let kind = parsed.host_str().unwrap_or("");
        if !kind.eq_ignore_ascii_case("totp") {
            bail!("unsupported otpauth type `{kind}`; only `totp` is supported");
        }

        let mut secret_str: Option<Zeroizing<String>> = None;
        let mut algorithm = Algorithm::Sha1;
        let mut digits: u32 = 6;
        let mut period: u64 = 30;
        let mut steam = false;

        for (k, v) in parsed.query_pairs() {
            match k.to_ascii_lowercase().as_str() {
                "secret" => {
                    secret_str = Some(Zeroizing::new(v.into_owned()));
                }
                "algorithm" => {
                    algorithm = match v.to_ascii_uppercase().as_str() {
                        "SHA1" => Algorithm::Sha1,
                        "SHA256" => Algorithm::Sha256,
                        "SHA512" => Algorithm::Sha512,
                        other => bail!("unsupported TOTP algorithm `{other}`"),
                    };
                }
                "digits" => {
                    digits = v
                        .parse::<u32>()
                        .map_err(|_| anyhow!("invalid TOTP digits `{v}`"))?;
                    if !(1..=10).contains(&digits) {
                        bail!("TOTP digits must be between 1 and 10");
                    }
                }
                "period" => {
                    period = v
                        .parse::<u64>()
                        .map_err(|_| anyhow!("invalid TOTP period `{v}`"))?;
                    if period == 0 {
                        bail!("TOTP period must be positive");
                    }
                }
                "encoder" if v.eq_ignore_ascii_case("steam") => {
                    steam = true;
                }
                _ => {}
            }
        }

        let secret_b32 = secret_str.ok_or_else(|| anyhow!("otpauth URI missing `secret`"))?;
        let secret = decode_base32(&secret_b32)?;
        if steam {
            digits = 5;
        }
        return Ok(TotpSpec {
            secret,
            algorithm,
            digits,
            period,
            steam,
        });
    }

    let secret = decode_base32(trimmed)?;
    Ok(TotpSpec {
        secret,
        algorithm: Algorithm::Sha1,
        digits: 6,
        period: 30,
        steam: false,
    })
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn compute_totp(spec: &TotpSpec, now_unix_secs: u64) -> Result<Zeroizing<String>> {
    let counter = (now_unix_secs / spec.period).to_be_bytes();
    let hash_bytes: Zeroizing<Vec<u8>> = match spec.algorithm {
        Algorithm::Sha1 => {
            let mut mac = Hmac::<Sha1>::new_from_slice(&spec.secret)
                .map_err(|_| anyhow!("TOTP HMAC-SHA1 initialization failed"))?;
            mac.update(&counter);
            Zeroizing::new(mac.finalize().into_bytes().to_vec())
        }
        Algorithm::Sha256 => {
            let mut mac = Hmac::<Sha256>::new_from_slice(&spec.secret)
                .map_err(|_| anyhow!("TOTP HMAC-SHA256 initialization failed"))?;
            mac.update(&counter);
            Zeroizing::new(mac.finalize().into_bytes().to_vec())
        }
        Algorithm::Sha512 => {
            let mut mac = Hmac::<Sha512>::new_from_slice(&spec.secret)
                .map_err(|_| anyhow!("TOTP HMAC-SHA512 initialization failed"))?;
            mac.update(&counter);
            Zeroizing::new(mac.finalize().into_bytes().to_vec())
        }
    };

    let offset = (hash_bytes[hash_bytes.len() - 1] & 0x0f) as usize;
    let bin_code: u32 = ((u32::from(hash_bytes[offset]) & 0x7f) << 24)
        | (u32::from(hash_bytes[offset + 1]) << 16)
        | (u32::from(hash_bytes[offset + 2]) << 8)
        | u32::from(hash_bytes[offset + 3]);

    if spec.steam {
        let mut n = bin_code;
        let mut code = String::with_capacity(5);
        for _ in 0..5 {
            code.push(STEAM_ALPHABET[(n % 26) as usize] as char);
            n /= 26;
        }
        return Ok(Zeroizing::new(code));
    }

    let modulo = 10u64.pow(spec.digits);
    let otp = u64::from(bin_code) % modulo;
    Ok(Zeroizing::new(format!(
        "{otp:0width$}",
        width = spec.digits as usize
    )))
}

/// Decode an RFC 4648 base32 string (ignoring whitespace and optional `=` padding).
fn decode_base32(input: &str) -> Result<Zeroizing<Vec<u8>>> {
    let mut out = Zeroizing::new(Vec::with_capacity(input.len() * 5 / 8 + 1));
    let mut buffer: u32 = 0;
    let mut bits_left: u8 = 0;
    let mut seen_padding = false;

    for ch in input.bytes() {
        if ch.is_ascii_whitespace() {
            continue;
        }
        if ch == b'=' {
            seen_padding = true;
            continue;
        }
        if seen_padding {
            bail!("invalid base32 TOTP secret: data after padding");
        }
        let val: u32 = match ch {
            b'A'..=b'Z' => u32::from(ch - b'A'),
            b'a'..=b'z' => u32::from(ch - b'a'),
            b'2'..=b'7' => u32::from(ch - b'2' + 26),
            _ => bail!("invalid base32 character in TOTP secret"),
        };
        buffer = (buffer << 5) | val;
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            out.push(((buffer >> bits_left) & 0xff) as u8);
        }
    }

    if out.is_empty() {
        bail!("TOTP secret is empty");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_appendix_b_vectors() {
        // RFC 6238 Appendix B test secrets (ASCII "12345678901234567890" and longer for SHA256/512)
        let sha1_secret = b"12345678901234567890".to_vec();
        let sha256_secret = b"12345678901234567890123456789012".to_vec();
        let sha512_secret =
            b"1234567890123456789012345678901234567890123456789012345678901234".to_vec();

        let cases: &[(u64, &str, &str, &str)] = &[
            (59, "94287082", "46119246", "90693936"),
            (1_111_111_109, "07081804", "68084774", "25091201"),
            (1_111_111_111, "14050471", "67062674", "99943326"),
            (1_234_567_890, "89005924", "91819424", "93441116"),
            (2_000_000_000, "69279037", "90698825", "38618901"),
            (20_000_000_000, "65353130", "77737706", "47863826"),
        ];

        for &(ts, expected_sha1, expected_sha256, expected_sha512) in cases {
            let s1 = TotpSpec {
                secret: Zeroizing::new(sha1_secret.clone()),
                algorithm: Algorithm::Sha1,
                digits: 8,
                period: 30,
                steam: false,
            };
            assert_eq!(&*compute_totp(&s1, ts).unwrap(), expected_sha1, "ts={ts}");

            let s256 = TotpSpec {
                secret: Zeroizing::new(sha256_secret.clone()),
                algorithm: Algorithm::Sha256,
                digits: 8,
                period: 30,
                steam: false,
            };
            assert_eq!(
                &*compute_totp(&s256, ts).unwrap(),
                expected_sha256,
                "ts={ts}"
            );

            let s512 = TotpSpec {
                secret: Zeroizing::new(sha512_secret.clone()),
                algorithm: Algorithm::Sha512,
                digits: 8,
                period: 30,
                steam: false,
            };
            assert_eq!(
                &*compute_totp(&s512, ts).unwrap(),
                expected_sha512,
                "ts={ts}"
            );
        }
    }

    #[test]
    fn rfc6238_via_otpauth_uri_and_plain_base32_and_steam() {
        // Base32 of "12345678901234567890" = GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ
        let uri = "otpauth://totp/Test:alice?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&algorithm=SHA1&digits=8&period=30";
        assert_eq!(&*generate_totp(uri, 59).unwrap(), "94287082");

        // Plain base32 with spaces and lowercase (6 digits, 30s, SHA1: 94287082 % 1_000_000 = 287082)
        assert_eq!(
            &*generate_totp("gezd gnbv gy3t qojq gezd gnbv gy3t qojq", 59).unwrap(),
            "287082"
        );

        // Steam 5-char code: verify 5 characters from STEAM_ALPHABET
        let steam = generate_totp("steam://JBSWY3DPEHPK3PXP", 59).unwrap();
        assert_eq!(steam.len(), 5);
        assert!(
            steam.bytes().all(|b| STEAM_ALPHABET.contains(&b)),
            "{:?}",
            *steam
        );
    }
}
