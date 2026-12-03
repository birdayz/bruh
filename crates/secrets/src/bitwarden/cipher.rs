//! Bitwarden cipher mapping and on-demand field decryption.
//!
//! Only non-secret metadata (`name`, `folder`, sanitized `hosts`, `username`,
//! custom field names/types, and field presence descriptors) is decrypted for
//! `list` and `inspect_for_approval`. Secret field values (`password`, `totp`,
//! `notes`, card numbers/CVVs, SSNs, hidden custom fields) remain encrypted in
//! memory and are decrypted solely inside `resolve_field`.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use zeroize::Zeroizing;

use crate::vault::{FieldDescriptor, FieldKind, ItemKind, custom_field_key, sanitize_hosts};

use super::api::SyncCipher;
use super::crypto::{SymmetricKey, decrypt_string, decrypt_symmetric_key};
use super::totp::generate_totp;

#[derive(Clone)]
pub struct CachedCipherMeta {
    pub id: String,
    pub name: String,
    pub kind: ItemKind,
    pub folder: Option<String>,
    pub hosts: Vec<String>,
    pub username: Option<String>,
    pub fields: Vec<FieldDescriptor>,
}

pub struct StoredCipher {
    pub meta: CachedCipherMeta,
    pub encrypted: SyncCipher,
}

fn push_field(fields: &mut Vec<FieldDescriptor>, key: &str, label: &str, kind: FieldKind) {
    fields.push(FieldDescriptor {
        key: key.to_string(),
        label: label.to_string(),
        kind,
        sensitive: kind.is_sensitive(),
    });
}

fn has_enc(opt: &Option<String>) -> bool {
    opt.as_deref().is_some_and(|s| !s.trim().is_empty())
}

fn decrypt_optional_meta(enc: Option<&str>, key: &SymmetricKey) -> Option<String> {
    let s = enc.map(str::trim).filter(|s| !s.is_empty())?;
    decrypt_string(s, key)
        .ok()
        .map(|z| z.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn cipher_base_key<'a>(
    cipher: &SyncCipher,
    user_key: &'a SymmetricKey,
    org_keys: &'a HashMap<String, SymmetricKey>,
) -> Result<&'a SymmetricKey> {
    if let Some(org_id) = cipher.organization_id.as_deref() {
        org_keys
            .get(org_id)
            .ok_or_else(|| anyhow!("missing organization key for Bitwarden item"))
    } else {
        Ok(user_key)
    }
}

fn resolve_item_key(
    cipher: &SyncCipher,
    base_key: &SymmetricKey,
) -> Result<Option<Zeroizing<SymmetricKey>>> {
    match cipher
        .key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(enc_item_key) => Ok(Some(decrypt_symmetric_key(
            enc_item_key,
            Some(base_key),
            None,
        )?)),
        None => Ok(None),
    }
}

/// Parse a `SyncCipher` into `StoredCipher` while keeping all secret values encrypted.
pub fn parse_sync_cipher(
    cipher: SyncCipher,
    folders: &HashMap<String, String>,
    user_key: &SymmetricKey,
    org_keys: &HashMap<String, SymmetricKey>,
) -> Result<Option<StoredCipher>> {
    if cipher.deleted_date.is_some() {
        return Ok(None);
    }

    let base_key = cipher_base_key(&cipher, user_key, org_keys)?;
    let item_key = resolve_item_key(&cipher, base_key)?;
    let eff_key = item_key.as_deref().unwrap_or(base_key);

    let name = decrypt_optional_meta(cipher.name.as_deref(), eff_key)
        .unwrap_or_else(|| "(unnamed)".to_string());

    let folder = cipher
        .folder_id
        .as_ref()
        .and_then(|fid| folders.get(fid).cloned());

    let kind = match cipher.cipher_type {
        1 => ItemKind::Login,
        2 => ItemKind::Note,
        3 => ItemKind::Card,
        4 => ItemKind::Identity,
        _ => ItemKind::Other,
    };

    let mut fields = Vec::new();
    let mut hosts = Vec::new();
    let mut username = None;

    if let Some(login) = &cipher.login {
        if let Some(u) = decrypt_optional_meta(login.username.as_deref(), eff_key) {
            username = Some(u);
            push_field(&mut fields, "username", "username", FieldKind::Username);
        }
        if has_enc(&login.password) {
            push_field(&mut fields, "password", "password", FieldKind::Password);
        }
        if has_enc(&login.totp) {
            push_field(&mut fields, "totp", "totp", FieldKind::Totp);
        }
        if let Some(uris) = &login.uris {
            let mut decrypted_uris = Vec::new();
            for u in uris {
                if let Some(raw_uri) = decrypt_optional_meta(u.uri.as_deref(), eff_key) {
                    decrypted_uris.push(raw_uri);
                }
            }
            hosts = sanitize_hosts(decrypted_uris.iter().map(String::as_str));
        }
    }

    if let Some(card) = &cipher.card {
        if has_enc(&card.cardholder_name) {
            push_field(
                &mut fields,
                "card.cardholderName",
                "cardholder name",
                FieldKind::CardHolder,
            );
        }
        if has_enc(&card.brand) {
            push_field(&mut fields, "card.brand", "brand", FieldKind::Text);
        }
        if has_enc(&card.number) {
            push_field(
                &mut fields,
                "card.number",
                "card number",
                FieldKind::CardNumber,
            );
        }
        if has_enc(&card.exp_month) {
            push_field(
                &mut fields,
                "card.expMonth",
                "expiration month",
                FieldKind::CardExpMonth,
            );
        }
        if has_enc(&card.exp_year) {
            push_field(
                &mut fields,
                "card.expYear",
                "expiration year",
                FieldKind::CardExpYear,
            );
        }
        if has_enc(&card.code) {
            push_field(
                &mut fields,
                "card.code",
                "security code",
                FieldKind::CardCode,
            );
        }
    }

    if let Some(identity) = &cipher.identity {
        if username.is_none()
            && let Some(u) = decrypt_optional_meta(identity.username.as_deref(), eff_key)
        {
            username = Some(u);
            push_field(&mut fields, "username", "username", FieldKind::Username);
        } else if has_enc(&identity.username) {
            push_field(
                &mut fields,
                "identity.username",
                "identity username",
                FieldKind::Username,
            );
        }
        let id_text_fields: [(&str, &str, &Option<String>, FieldKind); 17] = [
            ("identity.title", "title", &identity.title, FieldKind::Text),
            (
                "identity.firstName",
                "first name",
                &identity.first_name,
                FieldKind::Text,
            ),
            (
                "identity.middleName",
                "middle name",
                &identity.middle_name,
                FieldKind::Text,
            ),
            (
                "identity.lastName",
                "last name",
                &identity.last_name,
                FieldKind::Text,
            ),
            ("identity.email", "email", &identity.email, FieldKind::Text),
            ("identity.phone", "phone", &identity.phone, FieldKind::Text),
            (
                "identity.company",
                "company",
                &identity.company,
                FieldKind::Text,
            ),
            (
                "identity.address1",
                "address 1",
                &identity.address1,
                FieldKind::Text,
            ),
            (
                "identity.address2",
                "address 2",
                &identity.address2,
                FieldKind::Text,
            ),
            (
                "identity.address3",
                "address 3",
                &identity.address3,
                FieldKind::Text,
            ),
            ("identity.city", "city", &identity.city, FieldKind::Text),
            ("identity.state", "state", &identity.state, FieldKind::Text),
            (
                "identity.postalCode",
                "postal code",
                &identity.postal_code,
                FieldKind::Text,
            ),
            (
                "identity.country",
                "country",
                &identity.country,
                FieldKind::Text,
            ),
            ("identity.ssn", "SSN", &identity.ssn, FieldKind::HiddenText),
            (
                "identity.passportNumber",
                "passport number",
                &identity.passport_number,
                FieldKind::HiddenText,
            ),
            (
                "identity.licenseNumber",
                "license number",
                &identity.license_number,
                FieldKind::HiddenText,
            ),
        ];
        for (key, label, val, fkind) in id_text_fields {
            if has_enc(val) {
                push_field(&mut fields, key, label, fkind);
            }
        }
    }

    if has_enc(&cipher.notes) {
        push_field(&mut fields, "notes", "notes", FieldKind::Notes);
    }

    if let Some(custom) = &cipher.fields {
        for (idx, cf) in custom.iter().enumerate() {
            if !has_enc(&cf.value) {
                continue;
            }
            let dec_name = decrypt_optional_meta(cf.name.as_deref(), eff_key).unwrap_or_default();
            let key = custom_field_key(idx, &dec_name);
            let label = if dec_name.is_empty() {
                key.as_str()
            } else {
                dec_name.as_str()
            };
            let fkind = match cf.field_type {
                Some(1) => FieldKind::HiddenText,
                _ => FieldKind::Text,
            };
            push_field(&mut fields, &key, label, fkind);
        }
    }

    let meta = CachedCipherMeta {
        id: cipher.id.clone(),
        name,
        kind,
        folder,
        hosts,
        username,
        fields,
    };

    Ok(Some(StoredCipher {
        meta,
        encrypted: cipher,
    }))
}

/// Decrypt a single field value on demand inside `resolve_field`.
pub fn resolve_cipher_field(
    stored: &StoredCipher,
    field_key: &str,
    user_key: &SymmetricKey,
    org_keys: &HashMap<String, SymmetricKey>,
) -> Result<Zeroizing<String>> {
    let cipher = &stored.encrypted;
    let base_key = cipher_base_key(cipher, user_key, org_keys)?;
    let item_key = resolve_item_key(cipher, base_key)?;
    let eff_key = item_key.as_deref().unwrap_or(base_key);

    if field_key == "totp" {
        let enc_totp = cipher
            .login
            .as_ref()
            .and_then(|l| l.totp.as_deref())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("field `totp` not present on `{}`", stored.meta.name))?;
        let seed = decrypt_string(enc_totp, eff_key)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| anyhow!("system clock before Unix epoch"))?
            .as_secs();
        return generate_totp(&seed, now);
    }

    let enc_value: Option<&str> = match field_key {
        "username" => cipher
            .login
            .as_ref()
            .and_then(|l| l.username.as_deref())
            .or_else(|| cipher.identity.as_ref().and_then(|i| i.username.as_deref())),
        "password" => cipher.login.as_ref().and_then(|l| l.password.as_deref()),
        "notes" => cipher.notes.as_deref(),
        "card.cardholderName" => cipher
            .card
            .as_ref()
            .and_then(|c| c.cardholder_name.as_deref()),
        "card.brand" => cipher.card.as_ref().and_then(|c| c.brand.as_deref()),
        "card.number" => cipher.card.as_ref().and_then(|c| c.number.as_deref()),
        "card.expMonth" => cipher.card.as_ref().and_then(|c| c.exp_month.as_deref()),
        "card.expYear" => cipher.card.as_ref().and_then(|c| c.exp_year.as_deref()),
        "card.code" => cipher.card.as_ref().and_then(|c| c.code.as_deref()),
        "identity.username" => cipher.identity.as_ref().and_then(|i| i.username.as_deref()),
        "identity.title" => cipher.identity.as_ref().and_then(|i| i.title.as_deref()),
        "identity.firstName" => cipher
            .identity
            .as_ref()
            .and_then(|i| i.first_name.as_deref()),
        "identity.middleName" => cipher
            .identity
            .as_ref()
            .and_then(|i| i.middle_name.as_deref()),
        "identity.lastName" => cipher
            .identity
            .as_ref()
            .and_then(|i| i.last_name.as_deref()),
        "identity.email" => cipher.identity.as_ref().and_then(|i| i.email.as_deref()),
        "identity.phone" => cipher.identity.as_ref().and_then(|i| i.phone.as_deref()),
        "identity.company" => cipher.identity.as_ref().and_then(|i| i.company.as_deref()),
        "identity.address1" => cipher.identity.as_ref().and_then(|i| i.address1.as_deref()),
        "identity.address2" => cipher.identity.as_ref().and_then(|i| i.address2.as_deref()),
        "identity.address3" => cipher.identity.as_ref().and_then(|i| i.address3.as_deref()),
        "identity.city" => cipher.identity.as_ref().and_then(|i| i.city.as_deref()),
        "identity.state" => cipher.identity.as_ref().and_then(|i| i.state.as_deref()),
        "identity.postalCode" => cipher
            .identity
            .as_ref()
            .and_then(|i| i.postal_code.as_deref()),
        "identity.country" => cipher.identity.as_ref().and_then(|i| i.country.as_deref()),
        "identity.ssn" => cipher.identity.as_ref().and_then(|i| i.ssn.as_deref()),
        "identity.passportNumber" => cipher
            .identity
            .as_ref()
            .and_then(|i| i.passport_number.as_deref()),
        "identity.licenseNumber" => cipher
            .identity
            .as_ref()
            .and_then(|i| i.license_number.as_deref()),
        other => {
            let mut matched = None;
            if let Some(custom) = &cipher.fields {
                for (idx, cf) in custom.iter().enumerate() {
                    if !has_enc(&cf.value) {
                        continue;
                    }
                    let dec_name =
                        decrypt_optional_meta(cf.name.as_deref(), eff_key).unwrap_or_default();
                    if custom_field_key(idx, &dec_name) == other {
                        matched = cf.value.as_deref();
                        break;
                    }
                }
            }
            matched
        }
    };

    let enc = enc_value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("field `{field_key}` not present on `{}`", stored.meta.name))?;
    let val = decrypt_string(enc, eff_key)?;
    if val.is_empty() {
        bail!("field `{field_key}` is empty on `{}`", stored.meta.name);
    }
    Ok(val)
}
