//! The release key (src/relsign.rs), for scripts/sign-release.sh:
//!
//!   cargo run --release --example release-sign -- new-key <file>       makes one, prints the public half
//!   cargo run --release --example release-sign -- public <file>        prints the public half
//!   cargo run --release --example release-sign -- sign <file> <SHA256SUMS>   writes <SHA256SUMS>.sig
use std::io::Write;

use k256::elliptic_curve::Generate;
use k256::schnorr::SigningKey;

#[path = "../src/relsign.rs"]
mod relsign;

fn load(path: &str) -> Result<SigningKey, String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let b = hex::decode(s.trim()).map_err(|e| format!("{path}: {e}"))?;
    SigningKey::from_slice(&b).map_err(|e| format!("{path}: {e}"))
}

fn public(k: &SigningKey) -> String {
    hex::encode(k.verifying_key().to_bytes())
}

fn run(args: &[&str]) -> Result<(), String> {
    match args {
        ["new-key", path] => {
            let k = SigningKey::generate_from_rng(&mut rand::rng());
            // never over an existing key, and only for this user's eyes
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            let mut f = o.open(path).map_err(|e| format!("{path}: {e}"))?;
            writeln!(f, "{}", hex::encode(k.to_bytes())).map_err(|e| e.to_string())?;
            println!("{}", public(&k));
        }
        ["public", path] => println!("{}", public(&load(path)?)),
        ["sign", path, sums] => {
            let k = load(path)?;
            let data = std::fs::read(sums).map_err(|e| format!("{sums}: {e}"))?;
            let sig = k.sign_raw(&relsign::digest(&data), &rand::random::<[u8; 32]>()).map_err(|e| e.to_string())?;
            let sig = hex::encode(sig.to_bytes());
            if !relsign::verify(&public(&k), &data, &sig) {
                return Err("the signature does not verify".into());
            }
            std::fs::write(format!("{sums}.sig"), format!("{sig}\n")).map_err(|e| e.to_string())?;
        }
        _ => return Err("release-sign new-key <file> | public <file> | sign <file> <SHA256SUMS>".into()),
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
