//! Append-only evidence journal: one JSON object per line, each carrying the
//! SHA-256 of the line before it. Editing or removing any earlier line breaks
//! every hash after it, which `verify` reports.
//!
//! The chain shows the file was not edited after the fact. It does not prove
//! when a line was written: the timestamps are the keeper's own clock.

use crate::clock::utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Record {
    pub seq: u64,
    /// Unix seconds, by the keeper's clock.
    pub at: u64,
    pub utc: String,
    pub kind: String,
    pub data: Value,
    /// SHA-256 (hex) of the previous line, or 64 zeros for the first.
    pub prev: String,
}

pub struct Journal {
    path: PathBuf,
    file: File,
    next_seq: u64,
    head: String,
}

fn hash_line(line: &str) -> String {
    let digest = Sha256::digest(line.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

impl Journal {
    /// Opens the journal for appending, picking up the chain from its last line.
    pub fn open(path: &Path) -> Result<Journal, String> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            }
        }
        let (next_seq, head) = match last_line(path)? {
            Some(line) => {
                let rec: Record = serde_json::from_str(&line).map_err(|e| {
                    format!(
                        "{}: the last line is not a journal record ({e}); run `journal verify`",
                        path.display()
                    )
                })?;
                (rec.seq + 1, hash_line(&line))
            }
            None => (1, GENESIS.to_string()),
        };
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        Ok(Journal {
            path: path.to_path_buf(),
            file,
            next_seq,
            head,
        })
    }

    pub fn append(&mut self, at: u64, kind: &str, data: Value) -> Result<(), String> {
        let rec = Record {
            seq: self.next_seq,
            at,
            utc: utc(at),
            kind: kind.to_string(),
            data,
            prev: self.head.clone(),
        };
        let mut line = serde_json::to_string(&rec).map_err(|e| e.to_string())?;
        let head = hash_line(&line);
        line.push('\n');
        let io = |e: std::io::Error| format!("cannot append to {}: {e}", self.path.display());
        let start = self.file.metadata().map_err(io)?.len();
        let written = self
            .file
            .write_all(line.as_bytes())
            .and_then(|_| self.file.sync_data());
        if let Err(e) = written {
            // A full disk can leave half a line behind, which would break the
            // chain for good. Take it back.
            let _ = self.file.set_len(start);
            return Err(io(e));
        }
        self.head = head;
        self.next_seq += 1;
        Ok(())
    }
}

/// The last complete line of the file, read from its tail.
fn last_line(path: &Path) -> Result<Option<String>, String> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
    };
    let io = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
    let len = f.metadata().map_err(io)?.len();
    if len == 0 {
        return Ok(None);
    }
    let mut window: u64 = 64 * 1024;
    loop {
        let start = len.saturating_sub(window);
        f.seek(SeekFrom::Start(start)).map_err(io)?;
        let mut buf = Vec::new();
        Read::by_ref(&mut f).take(len - start).read_to_end(&mut buf).map_err(io)?;
        let text = String::from_utf8_lossy(&buf);
        let trimmed = text.trim_end_matches('\n');
        if let Some(i) = trimmed.rfind('\n') {
            return Ok(Some(trimmed[i + 1..].to_string()));
        }
        if start == 0 {
            return Ok(if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            });
        }
        window *= 4;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verified {
    pub records: u64,
    pub first_at: Option<u64>,
    pub last_at: Option<u64>,
}

/// Reads every record, checking sequence numbers and the hash chain.
pub fn read_verified(path: &Path) -> Result<(Vec<Record>, Verified), String> {
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                Vec::new(),
                Verified {
                    records: 0,
                    first_at: None,
                    last_at: None,
                },
            ))
        }
        Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
    };
    let mut records = Vec::new();
    let mut prev = GENESIS.to_string();
    let mut expected_seq = 1u64;
    for (i, line) in BufReader::new(f).lines().enumerate() {
        let n = i + 1;
        let line = line.map_err(|e| format!("line {n}: {e}"))?;
        if line.is_empty() {
            continue;
        }
        let rec: Record =
            serde_json::from_str(&line).map_err(|e| format!("line {n}: not a record: {e}"))?;
        if rec.seq != expected_seq {
            return Err(format!(
                "line {n}: sequence {} where {expected_seq} was expected (a record is missing or out of order)",
                rec.seq
            ));
        }
        if rec.prev != prev {
            return Err(format!(
                "line {n}: hash chain broken (an earlier line was changed or removed)"
            ));
        }
        prev = hash_line(&line);
        expected_seq += 1;
        records.push(rec);
    }
    let v = Verified {
        records: records.len() as u64,
        first_at: records.first().map(|r| r.at),
        last_at: records.last().map(|r| r.at),
    };
    Ok((records, v))
}

pub fn verify(path: &Path) -> Result<Verified, String> {
    read_verified(path).map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mk-journal-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("journal.jsonl")
    }

    #[test]
    fn appends_chain_and_reopen_continues_it() {
        let path = tmp("chain");
        {
            let mut j = Journal::open(&path).unwrap();
            j.append(100, "keeper_start", json!({})).unwrap();
            j.append(130, "heartbeat", json!({"open_swaps": 0})).unwrap();
        }
        {
            let mut j = Journal::open(&path).unwrap();
            j.append(160, "heartbeat", json!({"open_swaps": 1})).unwrap();
        }
        let (records, v) = read_verified(&path).unwrap();
        assert_eq!(v.records, 3);
        assert_eq!((v.first_at, v.last_at), (Some(100), Some(160)));
        assert_eq!(records[0].prev, GENESIS);
        assert_eq!(records[2].seq, 3);
        assert_eq!(records[1].utc, "1970-01-01T00:02:10Z");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn editing_or_deleting_a_line_is_detected() {
        let path = tmp("tamper");
        {
            let mut j = Journal::open(&path).unwrap();
            for i in 0..4 {
                j.append(100 + i, "heartbeat", json!({"n": i})).unwrap();
            }
        }
        let original = std::fs::read_to_string(&path).unwrap();

        let edited = original.replacen("\"n\":1", "\"n\":9", 1);
        std::fs::write(&path, &edited).unwrap();
        assert!(verify(&path).unwrap_err().contains("line 3: hash chain broken"));

        let lines: Vec<&str> = original.lines().collect();
        let dropped = format!("{}\n{}\n{}\n", lines[0], lines[2], lines[3]);
        std::fs::write(&path, dropped).unwrap();
        assert!(verify(&path).unwrap_err().contains("line 2: sequence 3"));

        std::fs::write(&path, &original).unwrap();
        assert_eq!(verify(&path).unwrap().records, 4);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_journal_is_empty_not_an_error() {
        let path = tmp("none");
        assert_eq!(verify(&path).unwrap().records, 0);
    }
}
