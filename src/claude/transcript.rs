//! Transcript scanning. A Claude transcript is an append-only JSONL file; a
//! delivered message counts as taken in once its smalltalk id (or the socket
//! msg_id) appears after the offset recorded at delivery time.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Current length of the transcript (0 if it does not exist yet).
pub fn len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Read the transcript from `offset` to the end. If the file is now shorter
/// than `offset` (rewritten), read it all. Returns (actual start, bytes).
pub fn read_from(path: &Path, offset: u64) -> std::io::Result<(u64, Vec<u8>)> {
    let mut f = File::open(path)?;
    let total = f.metadata()?.len();
    let start = if offset > total { 0 } else { offset };
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((total - start) as usize);
    f.read_to_end(&mut buf)?;
    Ok((start, buf))
}

pub fn contains(haystack: &[u8], needle: &str) -> bool {
    !needle.is_empty() && memchr::memmem::find(haystack, needle.as_bytes()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_from_offset_and_handles_rewrite() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.jsonl");
        assert_eq!(len(&p), 0);
        std::fs::write(&p, "{\"a\":\"old-id\"}\n").unwrap();
        let off = len(&p);
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, "{{\"b\":\"new-id\"}}").unwrap();
        let (start, bytes) = read_from(&p, off).unwrap();
        assert_eq!(start, off);
        assert!(contains(&bytes, "new-id"));
        assert!(!contains(&bytes, "old-id"));
        let (start, bytes) = read_from(&p, 10_000).unwrap();
        assert_eq!(start, 0);
        assert!(contains(&bytes, "old-id"));
        assert!(!contains(&bytes, ""));
    }
}
