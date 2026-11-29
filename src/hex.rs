//! Lowercase hex encoding for digest output.
//!
//! `digest` 0.11 (the RustCrypto line behind `sha2` 0.11) no longer implements
//! `LowerHex` for its output arrays, so every hash rendering in the crate goes
//! through this helper. The output is byte-identical to the old `{:x}` format:
//! two lowercase hex digits per byte, most significant nibble first.

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

pub fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        out.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::hex_lower;
    use sha2::{Digest, Sha256};

    /// Digests pinned on `sha2` 0.10.9 before the 0.11 move (computed with the
    /// crate itself, cross-checked against an independent implementation). If a
    /// future dependency change makes any of these move, every handle checksum,
    /// normalized document hash, text-unit id and content hash in the stored
    /// state silently changes meaning — that must never happen silently.
    #[test]
    fn sha256_output_is_pinned() {
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (
                Vec::new(),
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                b"alpha one is the first sentence.".to_vec(),
                "f324e24c777b062e094a728d11615020f0071b2b403d1702db4eee9fea09d0d8",
            ),
            (
                "章节标题：第一段从这里开始。".as_bytes().to_vec(),
                "b4f938a3a5f5252ba28fb168f2df1348ec2d1872148c533e5a623629b9354627",
            ),
            (
                (0..(1024 * 1024)).map(|i| (i % 251) as u8).collect(),
                "631b84027d6b9e52b539c4e8373622d23032dfadc64d60af87339c9037e4f769",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(hex_lower(Sha256::digest(&input)), expected);
        }
    }

    #[test]
    fn hex_lower_matches_byte_pairs() {
        assert_eq!(hex_lower([0x00, 0xff, 0x10, 0xab]), "00ff10ab");
        assert_eq!(hex_lower([]), "");
    }
}
