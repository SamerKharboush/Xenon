//! Signed remote pack-manifest tooling (ADR-0010; spec
//! `docs/specs/local-pack.md` §4). No openssl/python dependency.
//!
//! Subcommands:
//!
//! ```text
//! cargo run --example sign_manifest -- gen-key [--write-pub <path>]
//!     Print a new Ed25519 keypair. Public half is printed AND (with
//!     --write-pub) written to <path> (`assets/manifest.pub`); private half
//!     goes to STDOUT ONLY. Never writes the private key into the repo.
//!     Store it as the CI secret XENON_MANIFEST_KEY.
//!
//! cargo run --example sign_manifest -- sign <manifest> [out.sig]
//!     Detached Ed25519 signature over the EXACT bytes of <manifest>;
//!     private key read from env XENON_MANIFEST_KEY (base64 or hex seed).
//!     Writes base64 signature to <out.sig> (default `<manifest>.sig`).
//! ```

use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};

const KEY_ENV: &str = "XENON_MANIFEST_KEY";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("");
    match cmd {
        "gen-key" => gen_key(args.get(1..).unwrap_or(&[])),
        "sign" => sign(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  sign_manifest gen-key [--write-pub <path>]\n  sign_manifest sign <manifest> [out.sig]"
            );
            std::process::exit(2);
        }
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode_material(s: &str) -> Option<Vec<u8>> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = base64::engine::general_purpose::STANDARD.decode(t) {
        return Some(v);
    }
    if t.len() % 2 == 0 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        return (0..t.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&t[i..i + 2], 16).ok())
            .collect();
    }
    None
}

fn gen_key(args: &[String]) {
    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut seed);
    let sk = SigningKey::from_bytes(&seed);
    let pubkey_b64 = b64(&sk.verifying_key().to_bytes());
    let privkey_b64 = b64(&sk.to_bytes());

    let write_pub = args.iter().position(|a| a == "--write-pub").and_then(|i| args.get(i + 1));
    if let Some(path) = write_pub {
        let body = format!(
            "# Ed25519 manifest public key (base64, 32 bytes). See RELEASING.md \"Pack manifest\".\n{pubkey_b64}\n"
        );
        if let Err(e) = std::fs::write(path, body) {
            eprintln!("failed to write public key to {path}: {e}");
            std::process::exit(1);
        }
        eprintln!("wrote public key to {path}");
    }

    eprintln!("WARNING: store the PRIVATE key as repo secret {KEY_ENV}; it is printed to stdout ONLY and is never written to the repo. Keep it secret.");
    println!("public-key-base64: {pubkey_b64}");
    println!("private-key-base64: {privkey_b64}");
}

fn sign(args: &[String]) {
    let Some(manifest_path) = args.first() else {
        eprintln!("sign: missing <manifest>");
        std::process::exit(2);
    };
    let key_material = match std::env::var(KEY_ENV) {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("sign: {KEY_ENV} is not set (base64 or hex Ed25519 seed)");
            std::process::exit(1);
        }
    };
    let seed_bytes = match decode_material(&key_material) {
        Some(v) => v,
        None => {
            eprintln!("sign: {KEY_ENV} is not valid base64/hex");
            std::process::exit(1);
        }
    };
    let seed: [u8; 32] = match seed_bytes.try_into() {
        Ok(s) => s,
        Err(_) => {
            eprintln!("sign: key must be 32 bytes");
            std::process::exit(1);
        }
    };
    let sk = SigningKey::from_bytes(&seed);
    let raw = match std::fs::read(manifest_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("sign: read {manifest_path}: {e}");
            std::process::exit(1);
        }
    };
    let sig = sk.sign(&raw);
    let out = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| format!("{manifest_path}.sig"));
    let sig_b64 = b64(&sig.to_bytes());
    if let Err(e) = std::fs::write(&out, format!("{sig_b64}\n")) {
        eprintln!("sign: write {out}: {e}");
        std::process::exit(1);
    }
    eprintln!("wrote detached Ed25519 signature to {out}");
}
