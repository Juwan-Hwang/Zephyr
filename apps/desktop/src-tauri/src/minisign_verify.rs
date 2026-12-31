use std::path::Path;

/// Hardcoded Minisign Ed25519 public key for verifying Zephyr release signatures.
const ZEPHYR_PUBLIC_KEY: &str = "RWRkVQqGWolsGBbhZRpFQ3sPG/i4A2dGlf2E0NXJvZAviVd/I+sUzw1Z";

/// Verify `data` (anything readable and seekable) against a `.minisig` body
/// with the Zephyr public key. The one place the key and the verify options
/// are set, so a file and an in-memory document are checked the same way.
fn verify_reader<R: std::io::Read + std::io::Seek>(
    data: R,
    signature_content: &str,
) -> Result<(), String> {
    let public_key = minisign::PublicKey::from_base64(ZEPHYR_PUBLIC_KEY)
        .map_err(|e| format!("Failed to parse Minisign public key: {e}"))?;

    let signature_box = minisign::SignatureBox::from_string(signature_content)
        .map_err(|e| format!("Failed to decode Minisign signature: {e}"))?;

    minisign::verify(&public_key, &signature_box, data, true, false, false)
        .map_err(|e| format!("Minisign signature verification failed: {e}"))
}

/// Verify a Minisign Ed25519 signature against a file.
///
/// # Arguments
/// * `file_path` - Path to the file whose signature is being verified.
/// * `signature_content` - The full content of the `.minisig` signature file.
///
/// # Errors
/// Returns an error string if the public key cannot be parsed, the signature
/// cannot be decoded, the file cannot be read, or the signature verification fails.
pub fn verify_minisign_signature(file_path: &Path, signature_content: &str) -> Result<(), String> {
    // minisign::verify requires Read + Seek, and File implements both.
    let file = std::fs::File::open(file_path)
        .map_err(|e| format!("Failed to open file for signature verification: {e}"))?;
    verify_reader(file, signature_content)
}

/// Verify a Minisign Ed25519 signature against bytes already in memory (a
/// downloaded document that is never written to disk).
///
/// # Errors
/// Returns an error string if the public key cannot be parsed, the signature
/// cannot be decoded, or the signature verification fails.
pub fn verify_minisign_bytes(data: &[u8], signature_content: &str) -> Result<(), String> {
    verify_reader(std::io::Cursor::new(data), signature_content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_with_a_garbage_signature_are_rejected() {
        assert!(verify_minisign_bytes(b"{}", "not a signature").is_err());
    }

    #[test]
    fn bytes_signed_by_another_key_are_rejected() {
        // A well-formed signature from a throwaway key, not Zephyr's.
        let keypair =
            minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
                .unwrap();
        let data = b"{\"schema\":1}";
        let signature = minisign::sign(
            None,
            &keypair.sk,
            std::io::Cursor::new(&data[..]),
            None,
            None,
        )
        .unwrap();
        let error = verify_minisign_bytes(data, &signature.to_string()).unwrap_err();
        assert!(error.contains("verification failed"), "{error}");
    }
}
