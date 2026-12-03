#!/usr/bin/env python3
"""Independent Bitwarden cryptography oracle for bruh-secrets test vectors.

Run once via:
    uv run --with cryptography --with argon2-cffi python3 crates/secrets/tests/fixtures/gen_vectors.py
"""

import base64
import hashlib
import hmac
import json
from pathlib import Path

import argon2
from cryptography.hazmat.primitives import hashes, padding as sym_padding
from cryptography.hazmat.primitives.asymmetric import padding as asym_padding, rsa
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
from cryptography.hazmat.primitives.kdf.hkdf import HKDFExpand
from cryptography.hazmat.primitives.kdf.pbkdf2 import PBKDF2HMAC
from cryptography.hazmat.primitives.serialization import Encoding, NoEncryption, PrivateFormat


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def pbkdf2_master_key(password: str, email: str, iterations: int) -> bytes:
    kdf = PBKDF2HMAC(
        algorithm=hashes.SHA256(),
        length=32,
        salt=email.strip().lower().encode("utf-8"),
        iterations=iterations,
    )
    return kdf.derive(password.encode("utf-8"))


def argon2id_master_key(
    password: str, email: str, iterations: int, memory_mib: int, parallelism: int
) -> bytes:
    salt = hashlib.sha256(email.strip().lower().encode("utf-8")).digest()
    return argon2.low_level.hash_secret_raw(
        secret=password.encode("utf-8"),
        salt=salt,
        time_cost=iterations,
        memory_cost=memory_mib * 1024,
        parallelism=parallelism,
        hash_len=32,
        type=argon2.low_level.Type.ID,
    )


def master_password_hash(master_key: bytes, password: str) -> str:
    kdf = PBKDF2HMAC(
        algorithm=hashes.SHA256(),
        length=32,
        salt=password.encode("utf-8"),
        iterations=1,
    )
    return b64(kdf.derive(master_key))


def stretch_master_key(master_key: bytes) -> tuple[bytes, bytes]:
    enc_key = HKDFExpand(algorithm=hashes.SHA256(), length=32, info=b"enc").derive(master_key)
    mac_key = HKDFExpand(algorithm=hashes.SHA256(), length=32, info=b"mac").derive(master_key)
    return enc_key, mac_key


def det_iv(label: str) -> bytes:
    return hashlib.sha256(f"iv:{label}".encode("utf-8")).digest()[:16]


def enc_type2(key_64: bytes, plaintext: bytes, label: str) -> str:
    enc_key = key_64[:32]
    mac_key = key_64[32:]
    iv = det_iv(label)
    padder = sym_padding.PKCS7(128).padder()
    padded = padder.update(plaintext) + padder.finalize()
    cipher = Cipher(algorithms.AES(enc_key), modes.CBC(iv))
    encryptor = cipher.encryptor()
    ct = encryptor.update(padded) + encryptor.finalize()
    mac = hmac.new(mac_key, iv + ct, hashlib.sha256).digest()
    return f"2.{b64(iv)}|{b64(ct)}|{b64(mac)}"


def enc_type2_str(key_64: bytes, text: str, label: str) -> str:
    return enc_type2(key_64, text.encode("utf-8"), label)


def enc_type3(pub_key, plaintext: bytes) -> str:
    ct = pub_key.encrypt(
        plaintext,
        asym_padding.OAEP(
            mgf=asym_padding.MGF1(algorithm=hashes.SHA256()),
            algorithm=hashes.SHA256(),
            label=None,
        ),
    )
    return f"3.{b64(ct)}"


def enc_type4(pub_key, plaintext: bytes) -> str:
    ct = pub_key.encrypt(
        plaintext,
        asym_padding.OAEP(
            mgf=asym_padding.MGF1(algorithm=hashes.SHA1()),
            algorithm=hashes.SHA1(),
            label=None,
        ),
    )
    return f"4.{b64(ct)}"


def main() -> None:
    # 1. PBKDF2 account (Alice)
    alice_email = "Alice@Example.com"
    alice_pw = "correct-horse-battery-staple"
    alice_iters = 6000
    alice_mk = pbkdf2_master_key(alice_pw, alice_email, alice_iters)
    alice_pw_hash = master_password_hash(alice_mk, alice_pw)
    alice_s_enc, alice_s_mac = stretch_master_key(alice_mk)
    alice_stretched = alice_s_enc + alice_s_mac

    # 2. Argon2id account (Bob)
    bob_email = "Bob@Example.org"
    bob_pw = "argon2-vault-passphrase!"
    bob_iters = 2
    bob_mem = 16
    bob_par = 2
    bob_mk = argon2id_master_key(bob_pw, bob_email, bob_iters, bob_mem, bob_par)
    bob_pw_hash = master_password_hash(bob_mk, bob_pw)
    bob_s_enc, bob_s_mac = stretch_master_key(bob_mk)
    bob_stretched = bob_s_enc + bob_s_mac

    # 3. Alice's user key, RSA keypair, org key, and item keys
    alice_user_key = (
        hashlib.sha256(b"alice-user-enc").digest()
        + hashlib.sha256(b"alice-user-mac").digest()
    )
    alice_user_key_enc = enc_type2(alice_stretched, alice_user_key, "alice-user-key")

    rsa_priv = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    rsa_pub = rsa_priv.public_key()
    rsa_priv_der = rsa_priv.private_bytes(Encoding.DER, PrivateFormat.PKCS8, NoEncryption())
    alice_priv_key_enc = enc_type2(alice_user_key, rsa_priv_der, "alice-priv-key")

    org_key = (
        hashlib.sha256(b"acme-org-enc").digest()
        + hashlib.sha256(b"acme-org-mac").digest()
    )
    org_key_enc_type4 = enc_type4(rsa_pub, org_key)
    org_key_enc_type3 = enc_type3(rsa_pub, org_key)

    personal_item_key = (
        hashlib.sha256(b"personal-item-enc").digest()
        + hashlib.sha256(b"personal-item-mac").digest()
    )
    personal_item_key_enc = enc_type2(alice_user_key, personal_item_key, "personal-item-key")

    org_item_key = (
        hashlib.sha256(b"org-item-enc").digest()
        + hashlib.sha256(b"org-item-mac").digest()
    )
    org_item_key_enc = enc_type2(org_key, org_item_key, "org-item-key")

    # Bob's user key
    bob_user_key = (
        hashlib.sha256(b"bob-user-enc").digest()
        + hashlib.sha256(b"bob-user-mac").digest()
    )
    bob_user_key_enc = enc_type2(bob_stretched, bob_user_key, "bob-user-key")

    # Known-answer plaintext test
    sample_plain = "s3cr3t-v@lu3-with-utf8-✓"
    sample_ct = enc_type2_str(alice_user_key, sample_plain, "sample")

    # Vault ciphers for Alice (encrypted with personal/org/item keys)
    folder_work_name = enc_type2_str(alice_user_key, "Work", "folder-work")

    # Personal login item using per-item key
    gh_name = enc_type2_str(personal_item_key, "GitHub", "gh-name")
    gh_user = enc_type2_str(personal_item_key, "alice@example.com", "gh-user")
    gh_pass = enc_type2_str(personal_item_key, "gh-super-secret-pw!", "gh-pass")
    gh_totp = enc_type2_str(
        personal_item_key,
        "otpauth://totp/GitHub:alice?secret=JBSWY3DPEHPK3PXP&issuer=GitHub&algorithm=SHA1&digits=6&period=30",
        "gh-totp",
    )
    gh_uri = enc_type2_str(personal_item_key, "https://alice:badpass@github.com/login?foo=bar#frag", "gh-uri")
    gh_notes = enc_type2_str(personal_item_key, "Personal GitHub notes", "gh-notes")
    gh_cf_hidden_name = enc_type2_str(personal_item_key, "API Token", "gh-cf0-n")
    gh_cf_hidden_val = enc_type2_str(personal_item_key, "ghp_hidden_token_987", "gh-cf0-v")
    gh_cf_text_name = enc_type2_str(personal_item_key, "Environment", "gh-cf1-n")
    gh_cf_text_val = enc_type2_str(personal_item_key, "production", "gh-cf1-v")
    gh_cf_bool_name = enc_type2_str(personal_item_key, "SSO Enabled", "gh-cf2-n")
    gh_cf_bool_val = enc_type2_str(personal_item_key, "true", "gh-cf2-v")

    # Org login item using org key + item key
    org_name = enc_type2_str(org_item_key, "Acme AWS", "org-name")
    org_user = enc_type2_str(org_item_key, "ops@acme.internal", "org-user")
    org_pass = enc_type2_str(org_item_key, "org-root-secret-42!", "org-pass")
    org_uri = enc_type2_str(org_item_key, "https://console.aws.amazon.com/iam", "org-uri")

    # Card item (encrypted directly with user_key, no item key)
    card_name = enc_type2_str(alice_user_key, "Corporate Visa", "card-name")
    card_holder = enc_type2_str(alice_user_key, "Alice Example", "card-holder")
    card_number = enc_type2_str(alice_user_key, "4111111111114242", "card-num")
    card_exp_m = enc_type2_str(alice_user_key, "12", "card-m")
    card_exp_y = enc_type2_str(alice_user_key, "2029", "card-y")
    card_code = enc_type2_str(alice_user_key, "999", "card-cvv")

    # SecureNote item
    note_name = enc_type2_str(alice_user_key, "Recovery Codes", "note-name")
    note_body = enc_type2_str(alice_user_key, "code-1111-2222", "note-body")

    # Identity item
    id_name = enc_type2_str(alice_user_key, "Alice Identity", "id-name")
    id_first = enc_type2_str(alice_user_key, "Alice", "id-first")
    id_email = enc_type2_str(alice_user_key, "alice@example.com", "id-email")
    id_ssn = enc_type2_str(alice_user_key, "123-45-6789", "id-ssn")

    # Bob's single item
    bob_item_name = enc_type2_str(bob_user_key, "Bob Note", "bob-note-name")
    bob_item_notes = enc_type2_str(bob_user_key, "bob-secret-note", "bob-note-body")

    out = {
        "pbkdf2": {
            "email": alice_email,
            "password": alice_pw,
            "iterations": alice_iters,
            "master_key_hex": alice_mk.hex(),
            "master_password_hash": alice_pw_hash,
            "stretched_enc_hex": alice_s_enc.hex(),
            "stretched_mac_hex": alice_s_mac.hex(),
            "user_key_hex": alice_user_key.hex(),
            "user_key_enc": alice_user_key_enc,
            "private_key_enc": alice_priv_key_enc,
            "org_key_hex": org_key.hex(),
            "org_key_enc_type4": org_key_enc_type4,
            "org_key_enc_type3": org_key_enc_type3,
            "sample_plain": sample_plain,
            "sample_ct": sample_ct,
        },
        "argon2id": {
            "email": bob_email,
            "password": bob_pw,
            "iterations": bob_iters,
            "memory_mib": bob_mem,
            "parallelism": bob_par,
            "master_key_hex": bob_mk.hex(),
            "master_password_hash": bob_pw_hash,
            "stretched_enc_hex": bob_s_enc.hex(),
            "stretched_mac_hex": bob_s_mac.hex(),
            "user_key_enc": bob_user_key_enc,
            "bob_item_name": bob_item_name,
            "bob_item_notes": bob_item_notes,
        },
        "vault": {
            "folder_work_name": folder_work_name,
            "personal_item_key_enc": personal_item_key_enc,
            "gh_name": gh_name,
            "gh_user": gh_user,
            "gh_pass": gh_pass,
            "gh_totp": gh_totp,
            "gh_uri": gh_uri,
            "gh_notes": gh_notes,
            "gh_cf_hidden_name": gh_cf_hidden_name,
            "gh_cf_hidden_val": gh_cf_hidden_val,
            "gh_cf_text_name": gh_cf_text_name,
            "gh_cf_text_val": gh_cf_text_val,
            "gh_cf_bool_name": gh_cf_bool_name,
            "gh_cf_bool_val": gh_cf_bool_val,
            "org_item_key_enc": org_item_key_enc,
            "org_name": org_name,
            "org_user": org_user,
            "org_pass": org_pass,
            "org_uri": org_uri,
            "card_name": card_name,
            "card_holder": card_holder,
            "card_number": card_number,
            "card_exp_m": card_exp_m,
            "card_exp_y": card_exp_y,
            "card_code": card_code,
            "note_name": note_name,
            "note_body": note_body,
            "id_name": id_name,
            "id_first": id_first,
            "id_email": id_email,
            "id_ssn": id_ssn,
        },
    }

    dest = Path(__file__).with_name("vectors.json")
    dest.write_text(json.dumps(out, indent=2) + "\n")
    print(f"Wrote {dest}")


if __name__ == "__main__":
    main()
