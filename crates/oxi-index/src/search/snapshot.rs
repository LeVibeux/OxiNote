//! Persist per-note work only. Cross-file links and vocabulary postings are
//! rebuilt from the current inventory, so moves and deletions cannot linger.
use std::collections::HashMap;
use std::io::{self, Seek, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use oxi_core::{FileMeta, NotePath, ParsedNote, Result, VaultRead};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Doc, MetadataCache, SearchIndex};

#[derive(Serialize, Deserialize, PartialEq)]
struct Stamp {
    size: u64,
    modified: SystemTime,
    created: SystemTime,
}

impl From<FileMeta> for Stamp {
    fn from(meta: FileMeta) -> Self {
        Self {
            size: meta.size,
            modified: meta.modified,
            created: meta.created,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    stamp: Stamp,
    parsed: ParsedNote,
    doc: Doc,
}

// Change the format version when parsing or tokenization semantics change.
const VERSION: &[u8] = concat!("OxiNote-1-", env!("CARGO_PKG_VERSION"), "\n").as_bytes();

fn load(path: &Path) -> Option<HashMap<NotePath, Record>> {
    let bytes = std::fs::read(path).ok()?;
    let payload = bytes.strip_prefix(VERSION)?;
    let (digest, data) = payload.split_at_checked(32)?;
    if &Sha256::digest(data)[..] != digest {
        return None;
    }
    data.par_split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let record: Record = serde_json::from_slice(line).ok()?;
            Some((record.doc.path.clone(), record))
        })
        .collect()
}

fn save(path: &Path, records: &[Record]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(dir)?;
    // Write a private file next to the destination and atomically replace it.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(VERSION)?;
    let digest_pos = file.stream_position()?;
    file.write_all(&[0; 32])?;
    let mut digest = Sha256::new();
    let mut line = Vec::new();
    for record in records {
        line.clear();
        serde_json::to_writer(&mut line, record)?;
        line.push(b'\n');
        digest.update(&line);
        file.write_all(&line)?;
    }
    file.seek(io::SeekFrom::Start(digest_pos))?;
    file.write_all(&digest.finalize())?;
    file.persist(path)?;
    Ok(())
}

/// Build both indexes off the UI thread. Each new or changed Markdown file
/// is read once. The cache path must be private and unique to this vault.
pub fn build_indexes(
    vault: &(impl VaultRead + Sync),
    files: &[NotePath],
    snapshot: Option<&Path>,
) -> Result<(MetadataCache, SearchIndex)> {
    let mut previous = snapshot.and_then(load).unwrap_or_default();
    let notes: Vec<_> = files
        .iter()
        .filter(|p| p.is_markdown())
        .map(|p| (p, previous.remove(p)))
        .collect();
    let removed = !previous.is_empty();
    drop(previous);
    let changed = AtomicBool::new(removed);
    let records = notes
        .into_par_iter()
        .filter_map(|(p, cached)| {
            let fresh = || -> Result<Record> {
                let stamp = Stamp::from(vault.metadata(p)?);
                if let Some(record) = cached
                    && record.stamp == stamp
                {
                    return Ok(record);
                }
                changed.store(true, Ordering::Relaxed);
                let text = vault.read_to_string(p)?;
                Ok(Record {
                    stamp,
                    parsed: oxi_markdown::parse(&text),
                    doc: Doc::new(p.clone(), &text),
                })
            };
            // A note can disappear between the inventory and the read.
            // Its watcher event will also remove the provisional path.
            match fresh() {
                Err(_) if !vault.exists(p) => {
                    changed.store(true, Ordering::Relaxed);
                    None
                }
                other => Some(other),
            }
        })
        .collect::<Result<Vec<_>>>()?;
    if changed.into_inner()
        && let Some(path) = snapshot
        && let Err(e) = save(path, &records)
    {
        eprintln!("Cannot save index cache: {e}");
    }
    let mut metadata = MetadataCache::new();
    let mut search = SearchIndex::new();
    let parsed = records.into_iter().map(|r| {
        let path = r.doc.path.clone();
        search.insert_doc(r.doc);
        (path, Some(r.parsed))
    });
    let attachments = files
        .iter()
        .filter(|p| !p.is_markdown())
        .cloned()
        .map(|p| (p, None));
    metadata.extend_entries(parsed.chain(attachments));
    Ok((metadata, search))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxi_core::{MemoryVault, VaultWrite};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counted(MemoryVault, AtomicUsize);
    impl VaultRead for Counted {
        fn list_files(&self) -> Result<Vec<NotePath>> {
            self.0.list_files()
        }
        fn metadata(&self, p: &NotePath) -> Result<FileMeta> {
            self.0.metadata(p)
        }
        fn exists(&self, p: &NotePath) -> bool {
            self.0.exists(p)
        }
        fn read_bytes(&self, p: &NotePath) -> Result<Vec<u8>> {
            self.0.read_bytes(p)
        }
        fn read_to_string(&self, p: &NotePath) -> Result<String> {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.read_to_string(p)
        }
    }

    #[test]
    fn cold_warm_changed_and_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot");
        let v = Counted(
            MemoryVault::from_files([
                ("A.md", "---\naliases: [Résumé]\n---\n[[B]] #étude"),
                ("B.md", "Résumé et [[A]]\n- [ ] Lire"),
                ("image.png", "unused"),
            ]),
            AtomicUsize::new(0),
        );
        let a = NotePath::new("A.md").unwrap();
        let b = NotePath::new("B.md").unwrap();
        let build = |expected| {
            v.1.store(0, Ordering::Relaxed);
            let pair = build_indexes(&v, &v.list_files().unwrap(), Some(&path)).unwrap();
            assert_eq!(v.1.load(Ordering::Relaxed), expected);
            pair
        };
        let (cold, search) = build(2);
        let (warm, restored) = build(0);
        assert_eq!(warm.stats(), cold.stats());
        assert_eq!(warm.backlinks(&b), cold.backlinks(&b));
        let mentions = warm.indexed_mentions(&restored, &a);
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions, cold.unlinked_mentions_detailed(&v, &a));
        for q in ["tag:#étude", "task:Lire", "résumé", "file:B"] {
            assert_eq!(
                restored.search(q, &warm).unwrap(),
                search.search(q, &cold).unwrap()
            );
        }
        v.0.write(&b, "nouveau").unwrap();
        let (edited, s) = build(1);
        assert_eq!(s.search("nouveau", &edited).unwrap().len(), 1);
        assert!(edited.backlinks(&a).is_empty());
        let old_paths = v.list_files().unwrap();
        v.0.delete(&b).unwrap();
        let (during, _) = build_indexes(&v, &old_paths, Some(&path)).unwrap();
        assert!(!during.contains(&b));
        let (deleted, s) = build(0);
        assert!(!s.contains(&b));
        assert_eq!(deleted.stats().unresolved_links, 1);
        std::fs::write(&path, b"truncated").unwrap();
        build(1);
        build(0);
    }
}
