//! A vault owns its own receiver. Switching vaults drops it, so a late
//! worker can never install a previous vault's index in the new workspace.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use oxi_core::{Error, NotePath, Result, VaultRead};
use oxi_index::{MetadataCache, SearchIndex, search::build_indexes};
use sha2::{Digest, Sha256};

use super::{AppConfig, DiskVault, RealIndex};

pub(crate) struct Prepared {
    pub index: RealIndex,
    pub files: Vec<NotePath>,
    pub folders: Vec<String>,
}

pub(super) struct Pending {
    rx: Receiver<Result<(MetadataCache, SearchIndex)>>,
    // Edits, watcher events, creations and deletions since the inventory.
    touched: BTreeSet<NotePath>,
}

fn cache_path(root: &Path) -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", crate::APP_NAME)?;
    let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
    Some(
        dirs.cache_dir()
            .join("indexes")
            .join(format!("{key:x}.idx")),
    )
}

impl DiskVault {
    pub(crate) fn prepare(&mut self) -> Result<Prepared> {
        self.prepare_with_cache(cache_path(self.vault.root()))
    }

    fn prepare_with_cache(&mut self, snapshot: Option<PathBuf>) -> Result<Prepared> {
        let (files, folders) = self.vault.inventory()?;
        match self.vault.watch_inventory(files.clone()) {
            Ok(watcher) => self.watcher = Some(watcher),
            Err(e) => eprintln!("file watcher unavailable: {e}"),
        }
        let vault = self.vault.clone();
        let paths = files.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("vault-index".into())
            .spawn(move || {
                let indexes = build_indexes(&vault, &paths, snapshot.as_deref());
                let _ = tx.send(indexes);
            })?;
        let index = RealIndex {
            cache: MetadataCache::from_paths(&files),
            search: SearchIndex::new(),
            ignore: AppConfig::default(),
            pending: Some(Pending {
                rx,
                touched: BTreeSet::new(),
            }),
            failed: false,
        };
        Ok(Prepared {
            index,
            files,
            folders,
        })
    }
}

impl RealIndex {
    pub(super) fn touch(&mut self, path: &NotePath) {
        if let Some(pending) = &mut self.pending {
            pending.touched.insert(path.clone());
        }
    }

    pub(super) fn finish(&mut self, vault: &dyn VaultRead) -> Option<Result<()>> {
        let result = match self.pending.as_ref()?.rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(Error::Other("Index worker stopped".into())),
        };
        let pending = self.pending.take()?;
        self.failed = result.is_err();
        Some(result.map(|(mut cache, mut search)| {
            for p in pending.touched {
                if let Some(src) = self.search.source(&p) {
                    cache.update_from_source(&p, src);
                    search.update(&p, src);
                } else if vault.exists(&p) {
                    cache.insert_file(p);
                } else {
                    cache.remove_file(&p);
                    search.remove(&p);
                }
            }
            self.cache = cache;
            self.search = search;
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::IndexBackend;
    use std::time::{Duration, Instant};

    #[test]
    fn startup_keeps_edits_and_watcher_events() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("A.md"), "old").unwrap();
        std::fs::write(dir.path().join("B.md"), "[[A]]").unwrap();
        let mut vault = DiskVault::open(dir.path()).unwrap();
        let mut index = vault.prepare_with_cache(None).unwrap().index;
        let a = NotePath::new("A.md").unwrap();
        let b = NotePath::new("B.md").unwrap();
        let c = NotePath::new("C.md").unwrap();
        assert!(index.indexing());
        assert!(index.get(&a).is_none());
        assert!(index.rename_with_links(&vault, &a, &c).is_err());
        assert!(vault.exists(&a));
        index.update_from_source(&a, "edited [[B]]");
        std::fs::write(dir.path().join("C.md"), "[[B]]").unwrap();
        index.update_file(&vault, &c);
        let start = Instant::now();
        while index.indexing() {
            if let Some(done) = index.poll_index(&vault) {
                done.unwrap();
            }
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(index.backlinks(&a).len(), 1);
        assert_eq!(index.backlinks(&b).len(), 2);
        assert_eq!(index.search("edited").unwrap()[0].path, a);
        assert!(index.search("old").unwrap().is_empty());
        assert_eq!(vault.read_to_string(&a).unwrap(), "old");
    }
}
