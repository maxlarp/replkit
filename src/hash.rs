use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub fn normalize_sha256(value: &str) -> String {
    value
        .trim()
        .to_lowercase()
        .trim_start_matches("sha256:")
        .to_owned()
}

pub fn sha256_path(path: &Path) -> io::Result<String> {
    let metadata = fs::metadata(path)?;
    if metadata.is_dir() {
        sha256_dir(path)
    } else {
        sha256_file(path)
    }
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];

    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    let digest = hasher.finalize();
    Ok(hex(digest.as_slice()))
}

fn sha256_dir(root: &Path) -> io::Result<String> {
    let mut entries = Vec::new();
    collect_entries(root, root, &mut entries)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut hasher = Sha256::new();
    for (relative, kind) in entries {
        hasher.update(kind.tag());
        hasher.update([0]);
        hasher.update(relative.as_bytes());
        hasher.update([0]);

        match kind {
            EntryKind::File(path) => {
                let file_hash = sha256_file(&path)?;
                hasher.update(file_hash.as_bytes());
            }
            EntryKind::Symlink(target) => {
                hasher.update(target.to_string_lossy().as_bytes());
            }
            EntryKind::Dir => {}
        }
    }

    let digest = hasher.finalize();
    Ok(hex(digest.as_slice()))
}

enum EntryKind {
    Dir,
    File(PathBuf),
    Symlink(PathBuf),
}

impl EntryKind {
    fn tag(&self) -> &'static [u8] {
        match self {
            EntryKind::Dir => b"dir",
            EntryKind::File(_) => b"file",
            EntryKind::Symlink(_) => b"link",
        }
    }
}

fn collect_entries(
    root: &Path,
    directory: &Path,
    entries: &mut Vec<(String, EntryKind)>,
) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            entries.push((relative, EntryKind::Dir));
            collect_entries(root, &path, entries)?;
        } else if file_type.is_symlink() {
            entries.push((relative, EntryKind::Symlink(fs::read_link(&path)?)));
        } else {
            entries.push((relative, EntryKind::File(path)));
        }
    }

    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "replkit-hash-{}-{name}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hashes_a_file() {
        let dir = temp_dir("file");
        let path = dir.join("hello.txt");
        fs::write(&path, "hello").unwrap();

        assert_eq!(
            sha256_file(&path).unwrap(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hashes_a_directory_deterministically() {
        let dir = temp_dir("directory");
        fs::write(dir.join("a.txt"), "hello").unwrap();
        fs::write(dir.join("b.txt"), "world").unwrap();

        let first = sha256_path(&dir).unwrap();
        let second = sha256_path(&dir).unwrap();
        assert_eq!(first, second);

        fs::write(dir.join("b.txt"), "changed").unwrap();
        assert_ne!(first, sha256_path(&dir).unwrap());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalizes_hashes() {
        assert_eq!(normalize_sha256("  SHA256:ABC123  "), "abc123");
    }
}
