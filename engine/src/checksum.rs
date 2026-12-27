use sha2::digest::Digest;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

/// Whether the file at `path` has the checksum in `pasted`. It only reads: a mismatch keeps the file.
/// Must be called inside a Tokio runtime.
pub async fn verify(path: &Path, pasted: &str) -> Result<bool, String> {
    // Download pages and tools wrap it in a label or a file name: "SHA256: …", "…  setup.exe".
    let expected = pasted
        .split(|c: char| c.is_whitespace() || c == ':' || c == '=')
        .find(|word| matches!(word.len(), 32 | 40 | 64 | 128) && word.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("That isn't an MD5, SHA-1, SHA-256 or SHA-512 checksum.")?
        .to_ascii_lowercase();
    let hash = match expected.len() {
        32 => hash::<md5::Md5>,
        40 => hash::<sha1::Sha1>,
        64 => hash::<sha2::Sha256>,
        _ => hash::<sha2::Sha512>,
    };
    let path = PathBuf::from(path);
    // Reading a large file takes a while, so keep it off the async threads.
    tokio::task::spawn_blocking(move || hash(&path))
        .await
        .map_err(|error| format!("Couldn't check the file: {error}."))?
        .map(|actual| actual == expected)
        .map_err(|error| format!("Couldn't read the file: {error}."))
}

fn hash<D: Digest>(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = D::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
