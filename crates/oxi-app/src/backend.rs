//! Thin abstraction layer between the application state and the upstream
//! crates (`oxi-vault`, `oxi-index`, `oxi-graph`).
//!
//! The app talks to a [`VaultBackend`] and an [`IndexBackend`] so that
//! [`crate::state::AppState`] can be unit-tested with an in-memory vault and
//! so that the `--demo` mode can run on hand-made data. The real
//! implementations ([`DiskVault`], [`RealIndex`], [`ForceEngine`]) are pure
//! delegation to the upstream public APIs.

pub(crate) mod startup;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::RwLock;
use std::sync::mpsc::Receiver;

use oxi_core::{
    Error, FileMeta, GraphData, LinkResolver, MemoryVault, NotePath, ParsedNote, Result,
    VaultEvent, VaultRead, VaultWrite,
};
use oxi_graph::{ForceLayout, ForceParams, Vec2};
use oxi_index::{
    Backlink, GraphOptions, MetadataCache, PropertyInfo, ResolvedLink, SearchIndex, SearchResult,
    TagNode,
};
use oxi_vault::{
    AppConfig, DailyNotesConfig, Date, PropertyType, TemplatesConfig, Vault, VaultWatcher,
};

// ---------------------------------------------------------------------------
// Vault
// ---------------------------------------------------------------------------

/// Everything the app needs from a vault, on top of [`VaultWrite`].
pub trait VaultBackend: VaultWrite {
    /// Display name of the vault.
    fn name(&self) -> String;
    /// Folder on disk, if any.
    fn root(&self) -> Option<PathBuf>;
    /// All folders (vault-relative, sorted).
    fn list_folders(&self) -> Result<Vec<String>>;
    fn create_folder(&self, folder: &str) -> Result<()>;
    /// Create `"<name>.md"` in `folder`, deduplicating the name like Obsidian.
    fn create_note(&self, folder: &str, name: &str, contents: &str) -> Result<NotePath>;
    /// Delete a folder and everything inside it.
    fn delete_folder(&self, folder: &str) -> Result<()>;
    fn app_config(&self) -> Result<AppConfig>;
    fn open_daily_note(&self, date: Date) -> Result<NotePath>;
    /// Start the file watcher (no-op for in-memory vaults).
    fn start_watching(&mut self) -> Result<()>;
    /// Drain pending external change events.
    fn poll_events(&mut self) -> Vec<VaultEvent>;
    /// Write a binary file (pasted/dropped attachments), creating folders.
    fn write_bytes(&self, path: &NotePath, bytes: &[u8]) -> Result<()>;
    /// A free path for a new attachment named `file_name` pasted into
    /// `note`, honouring `attachmentFolderPath`. Nothing is created.
    fn attachment_path(&self, note: Option<&NotePath>, file_name: &str) -> Result<NotePath> {
        let folder = self.app_config()?.attachment_folder(note);
        let (stem, ext) = match file_name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (file_name.to_string(), String::new()),
        };
        let mut candidate = NotePath::join(&folder, file_name)?;
        let mut n = 1;
        while self.exists(&candidate) {
            candidate = NotePath::join(&folder, &format!("{stem} {n}{ext}"))?;
            n += 1;
        }
        Ok(candidate)
    }
    /// Property types (`.obsidian/types.json` plus the built-in ones).
    fn property_types(&self) -> BTreeMap<String, PropertyType>;
    /// Assign a type to a property.
    fn set_property_type(&self, key: &str, ty: PropertyType) -> Result<()>;

    // ----- `.obsidian/*.json` configuration (workspace, settings) -------

    /// Contents of `.obsidian/<name>`, if it exists.
    fn read_config_file(&self, name: &str) -> Option<String> {
        let path = self.root()?.join(oxi_vault::CONFIG_DIR).join(name);
        std::fs::read_to_string(path).ok()
    }
    /// Write `.obsidian/<name>` (atomically on disk).
    fn write_config_file(&self, name: &str, contents: &str) -> Result<()> {
        let Some(root) = self.root() else {
            return Ok(());
        };
        let dir = root.join(oxi_vault::CONFIG_DIR);
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, contents)?;
        std::fs::rename(&tmp, dir.join(name))?;
        Ok(())
    }
    /// Write `.obsidian/app.json`, preserving unknown keys.
    fn save_app_config(&self, config: &AppConfig) -> Result<()> {
        let existing = self
            .read_config_file("app.json")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let map = config.to_json_map_preserving(&existing);
        let json = serde_json::to_string_pretty(&map).map_err(|e| Error::Other(e.to_string()))?;
        self.write_config_file("app.json", &json)
    }
    fn daily_notes_config(&self) -> Result<DailyNotesConfig> {
        Ok(self
            .read_config_file("daily-notes.json")
            .map(|s| DailyNotesConfig::from_json_str(&s))
            .unwrap_or_default())
    }
    fn save_daily_notes_config(&self, config: &DailyNotesConfig) -> Result<()> {
        let existing = self
            .read_config_file("daily-notes.json")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let json = serde_json::to_string_pretty(&config.to_json_map(&existing))
            .map_err(|e| Error::Other(e.to_string()))?;
        self.write_config_file("daily-notes.json", &json)
    }
    fn templates_config(&self) -> Result<TemplatesConfig> {
        Ok(self
            .read_config_file("templates.json")
            .map(|s| TemplatesConfig::from_json_str(&s))
            .unwrap_or_default())
    }
    fn save_templates_config(&self, config: &TemplatesConfig) -> Result<()> {
        let existing = self
            .read_config_file("templates.json")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let json = serde_json::to_string_pretty(&config.to_json_map(&existing))
            .map_err(|e| Error::Other(e.to_string()))?;
        self.write_config_file("templates.json", &json)
    }
    /// Template notes from the configured templates folder.
    fn list_templates(&self) -> Result<Vec<NotePath>> {
        let Some(folder) = self.templates_config()?.folder else {
            return Ok(Vec::new());
        };
        let prefix = format!("{}/", folder.trim_matches('/'));
        Ok(self
            .list_files()?
            .into_iter()
            .filter(|f| f.is_markdown() && f.as_str().starts_with(&prefix))
            .collect())
    }
    /// Expand template `template` for a note titled `title`, now.
    fn render_template(&self, template: &NotePath, title: &str) -> Result<String> {
        let raw = self.read_to_string(template)?;
        let config = self.templates_config()?;
        Ok(oxi_vault::expand_template(
            &raw,
            &oxi_vault::TemplateContext::now(title),
            &config,
        ))
    }
}

/// The on-disk vault from `oxi-vault`, plus its watcher.
pub struct DiskVault {
    vault: Vault,
    watcher: Option<(VaultWatcher, Receiver<VaultEvent>)>,
}

impl DiskVault {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if !root.is_dir() {
            return Err(Error::InvalidPath(root.display().to_string()));
        }
        Ok(Self {
            vault: Vault::open(&root)?,
            watcher: None,
        })
    }
}

impl VaultRead for DiskVault {
    fn list_files(&self) -> Result<Vec<NotePath>> {
        self.vault.list_files()
    }
    fn read_to_string(&self, path: &NotePath) -> Result<String> {
        self.vault.read_to_string(path)
    }
    fn read_bytes(&self, path: &NotePath) -> Result<Vec<u8>> {
        self.vault.read_bytes(path)
    }
    fn metadata(&self, path: &NotePath) -> Result<FileMeta> {
        self.vault.metadata(path)
    }
    fn exists(&self, path: &NotePath) -> bool {
        self.vault.exists(path)
    }
}

impl VaultWrite for DiskVault {
    fn write(&self, path: &NotePath, contents: &str) -> Result<()> {
        self.vault.write(path, contents)
    }
    fn rename(&self, from: &NotePath, to: &NotePath) -> Result<()> {
        self.vault.rename(from, to)
    }
    fn delete(&self, path: &NotePath) -> Result<()> {
        self.vault.delete(path)
    }
}

impl VaultBackend for DiskVault {
    fn name(&self) -> String {
        self.vault.name()
    }
    fn root(&self) -> Option<PathBuf> {
        Some(self.vault.root().to_path_buf())
    }
    fn list_folders(&self) -> Result<Vec<String>> {
        self.vault.list_folders()
    }
    fn create_folder(&self, folder: &str) -> Result<()> {
        self.vault.create_folder(folder)
    }
    fn create_note(&self, folder: &str, name: &str, contents: &str) -> Result<NotePath> {
        self.vault.create_note(folder, name, contents)
    }
    fn delete_folder(&self, folder: &str) -> Result<()> {
        self.vault.delete_folder(folder)
    }
    fn app_config(&self) -> Result<AppConfig> {
        self.vault.app_config()
    }
    fn open_daily_note(&self, date: Date) -> Result<NotePath> {
        self.vault.open_daily_note(date)
    }
    fn start_watching(&mut self) -> Result<()> {
        self.watcher = Some(self.vault.watch()?);
        Ok(())
    }
    fn poll_events(&mut self) -> Vec<VaultEvent> {
        match &self.watcher {
            Some((_, rx)) => rx.try_iter().collect(),
            None => Vec::new(),
        }
    }
    fn write_bytes(&self, path: &NotePath, bytes: &[u8]) -> Result<()> {
        self.vault.write_bytes(path, bytes)
    }
    fn attachment_path(&self, note: Option<&NotePath>, file_name: &str) -> Result<NotePath> {
        self.vault.available_attachment_path(note, file_name)
    }
    fn property_types(&self) -> BTreeMap<String, PropertyType> {
        self.vault.property_types().unwrap_or_default()
    }
    fn set_property_type(&self, key: &str, ty: PropertyType) -> Result<()> {
        self.vault.set_property_type(key, ty)
    }
    fn save_app_config(&self, config: &AppConfig) -> Result<()> {
        self.vault.save_app_config(config)
    }
    fn daily_notes_config(&self) -> Result<DailyNotesConfig> {
        self.vault.daily_notes_config()
    }
    fn save_daily_notes_config(&self, config: &DailyNotesConfig) -> Result<()> {
        self.vault.save_daily_notes_config(config)
    }
    fn templates_config(&self) -> Result<TemplatesConfig> {
        self.vault.templates_config()
    }
    fn save_templates_config(&self, config: &TemplatesConfig) -> Result<()> {
        self.vault.save_templates_config(config)
    }
    fn list_templates(&self) -> Result<Vec<NotePath>> {
        self.vault.list_templates()
    }
    fn render_template(&self, template: &NotePath, title: &str) -> Result<String> {
        self.vault.render_template(template, title)
    }
}

/// In-memory vault (tests and `--demo`). Text files live in a
/// [`MemoryVault`]; binary attachments in a side map. External changes can be
/// simulated with [`MemVault::external_write`].
#[derive(Default)]
pub struct MemVault {
    name: String,
    text: MemoryVault,
    binary: RwLock<BTreeMap<NotePath, Vec<u8>>>,
    folders: RwLock<BTreeSet<String>>,
    pending: RwLock<Vec<VaultEvent>>,
    types: RwLock<BTreeMap<String, PropertyType>>,
    /// In-memory `.obsidian/*.json` files.
    config_files: RwLock<BTreeMap<String, String>>,
    /// Config returned by [`VaultBackend::app_config`].
    pub config: AppConfig,
}

impl MemVault {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ..Self::default()
        }
    }

    pub fn with_files<'a>(name: &str, files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let v = Self::new(name);
        for (p, c) in files {
            if let Ok(p) = NotePath::new(p) {
                let _ = v.text.write(&p, c);
            }
        }
        v
    }

    pub fn add_binary(&self, path: &NotePath, bytes: Vec<u8>) {
        if let Ok(mut b) = self.binary.write() {
            b.insert(path.clone(), bytes);
        }
    }

    /// Simulate a change made by another program: writes the file and queues
    /// a watcher event.
    #[cfg(test)]
    pub fn external_write(&self, path: &NotePath, contents: &str) -> Result<()> {
        let existed = self.exists(path);
        self.text.write(path, contents)?;
        if let Ok(mut p) = self.pending.write() {
            p.push(if existed {
                VaultEvent::Modified(path.clone())
            } else {
                VaultEvent::Created(path.clone())
            });
        }
        Ok(())
    }

    fn lock_err() -> Error {
        Error::Other("memory vault lock poisoned".into())
    }
}

impl VaultRead for MemVault {
    fn list_files(&self) -> Result<Vec<NotePath>> {
        let mut files = self.text.list_files()?;
        files.extend(
            self.binary
                .read()
                .map_err(|_| Self::lock_err())?
                .keys()
                .cloned(),
        );
        files.sort();
        files.dedup();
        Ok(files)
    }
    fn read_to_string(&self, path: &NotePath) -> Result<String> {
        self.text.read_to_string(path)
    }
    fn read_bytes(&self, path: &NotePath) -> Result<Vec<u8>> {
        if let Some(b) = self.binary.read().map_err(|_| Self::lock_err())?.get(path) {
            return Ok(b.clone());
        }
        self.text.read_bytes(path)
    }
    fn metadata(&self, path: &NotePath) -> Result<FileMeta> {
        self.text.metadata(path)
    }
    fn exists(&self, path: &NotePath) -> bool {
        self.text.exists(path) || self.binary.read().is_ok_and(|b| b.contains_key(path))
    }
}

impl VaultWrite for MemVault {
    fn write(&self, path: &NotePath, contents: &str) -> Result<()> {
        self.text.write(path, contents)
    }
    fn rename(&self, from: &NotePath, to: &NotePath) -> Result<()> {
        if self.exists(to) {
            return Err(Error::AlreadyExists(to.clone()));
        }
        let moved = {
            let mut b = self.binary.write().map_err(|_| Self::lock_err())?;
            match b.remove(from) {
                Some(bytes) => {
                    b.insert(to.clone(), bytes);
                    true
                }
                None => false,
            }
        };
        if moved {
            Ok(())
        } else {
            self.text.rename(from, to)
        }
    }
    fn delete(&self, path: &NotePath) -> Result<()> {
        let removed = self
            .binary
            .write()
            .map_err(|_| Self::lock_err())?
            .remove(path)
            .is_some();
        if removed {
            Ok(())
        } else {
            self.text.delete(path)
        }
    }
}

impl VaultBackend for MemVault {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn root(&self) -> Option<PathBuf> {
        None
    }
    fn list_folders(&self) -> Result<Vec<String>> {
        let mut out: BTreeSet<String> = self.folders.read().map_err(|_| Self::lock_err())?.clone();
        for f in self.list_files()? {
            let mut parent = f.parent();
            while let Some(p) = parent {
                out.insert(p.to_string());
                parent = p.rfind('/').map(|i| &p[..i]);
            }
        }
        Ok(out.into_iter().collect())
    }
    fn create_folder(&self, folder: &str) -> Result<()> {
        let p = NotePath::new(folder)?;
        self.folders
            .write()
            .map_err(|_| Self::lock_err())?
            .insert(p.as_str().to_string());
        Ok(())
    }
    fn create_note(&self, folder: &str, name: &str, contents: &str) -> Result<NotePath> {
        let mut candidate = NotePath::join(folder, &format!("{name}.md"))?;
        let mut n = 1;
        while self.exists(&candidate) {
            candidate = NotePath::join(folder, &format!("{name} {n}.md"))?;
            n += 1;
        }
        self.text.write(&candidate, contents)?;
        Ok(candidate)
    }
    fn delete_folder(&self, folder: &str) -> Result<()> {
        let prefix = format!("{folder}/");
        for f in self.list_files()? {
            if f.as_str().starts_with(&prefix) {
                self.delete(&f)?;
            }
        }
        self.folders
            .write()
            .map_err(|_| Self::lock_err())?
            .retain(|f| f != folder && !f.starts_with(&prefix));
        Ok(())
    }
    fn app_config(&self) -> Result<AppConfig> {
        Ok(match self.read_config_file("app.json") {
            Some(s) => AppConfig::from_json_str(&s),
            None => self.config.clone(),
        })
    }
    fn read_config_file(&self, name: &str) -> Option<String> {
        self.config_files.read().ok()?.get(name).cloned()
    }
    fn daily_notes_config(&self) -> Result<DailyNotesConfig> {
        // Matches the fixed layout of [`MemVault::open_daily_note`].
        Ok(DailyNotesConfig {
            folder: "Journal".into(),
            ..DailyNotesConfig::default()
        })
    }
    fn write_config_file(&self, name: &str, contents: &str) -> Result<()> {
        self.config_files
            .write()
            .map_err(|_| Self::lock_err())?
            .insert(name.to_string(), contents.to_string());
        Ok(())
    }
    fn open_daily_note(&self, date: Date) -> Result<NotePath> {
        let path = NotePath::new(format!(
            "Journal/{:04}-{:02}-{:02}.md",
            date.year, date.month, date.day
        ))?;
        if !self.exists(&path) {
            self.text.write(&path, &format!("# {}\n\n", path.stem()))?;
        }
        Ok(path)
    }
    fn start_watching(&mut self) -> Result<()> {
        Ok(())
    }
    fn poll_events(&mut self) -> Vec<VaultEvent> {
        self.pending
            .write()
            .map(|mut p| std::mem::take(&mut *p))
            .unwrap_or_default()
    }
    fn write_bytes(&self, path: &NotePath, bytes: &[u8]) -> Result<()> {
        self.add_binary(path, bytes.to_vec());
        Ok(())
    }
    fn property_types(&self) -> BTreeMap<String, PropertyType> {
        let mut out = self.types.read().map(|t| t.clone()).unwrap_or_default();
        for (k, t) in oxi_vault::BUILTIN_PROPERTY_TYPES {
            out.retain(|key, _| !key.eq_ignore_ascii_case(k));
            out.insert(k.to_string(), t);
        }
        out
    }
    fn set_property_type(&self, key: &str, ty: PropertyType) -> Result<()> {
        if key.trim().is_empty() {
            return Err(Error::Other("empty property name".into()));
        }
        let mut types = self.types.write().map_err(|_| Self::lock_err())?;
        types.retain(|k, _| !k.eq_ignore_ascii_case(key));
        types.insert(key.to_string(), ty);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Index
// ---------------------------------------------------------------------------

/// Everything the app needs from the metadata cache and the search index.
pub trait IndexBackend: LinkResolver {
    fn indexing(&self) -> bool {
        false
    }
    fn poll_index(&mut self, _vault: &dyn VaultRead) -> Option<Result<()>> {
        None
    }
    fn require_complete(&self) -> Result<()> {
        Ok(())
    }
    /// Text used to compute mention offsets, when the index retains it.
    fn indexed_source(&self, _path: &NotePath) -> Option<&str> {
        None
    }
    fn files(&self) -> Vec<NotePath>;
    fn get(&self, path: &NotePath) -> Option<&ParsedNote>;
    fn backlinks(&self, path: &NotePath) -> Vec<Backlink>;
    fn unlinked_mentions(&self, vault: &dyn VaultRead, path: &NotePath) -> Vec<NotePath>;
    fn outgoing(&self, path: &NotePath) -> Vec<ResolvedLink>;
    fn tags(&self) -> BTreeMap<String, usize>;
    /// Every property key of the vault (lowercased key -> info).
    fn properties(&self) -> BTreeMap<String, PropertyInfo>;
    /// Distinct values of a property with their note counts.
    fn property_values(&self, key: &str) -> BTreeMap<String, usize>;
    /// Notes having a property (case-insensitive key).
    fn files_with_property(&self, key: &str) -> Vec<NotePath>;
    /// Tag hierarchy with counts.
    fn tag_tree(&self) -> Vec<TagNode>;
    /// Tag autocomplete: `(name, count)`, best first.
    fn tag_suggestions(&self, prefix: &str, limit: usize) -> Vec<(String, usize)>;
    /// Notes having a tag or one of its nested children.
    fn files_with_tag(&self, tag: &str) -> Vec<NotePath>;
    fn graph(&self, options: &GraphOptions) -> GraphData;
    fn link_text_for(&self, target: &NotePath, from: &NotePath) -> String;
    /// File created/modified on disk.
    fn update_file(&mut self, vault: &dyn VaultRead, path: &NotePath);
    /// Unsaved editor buffer changed.
    fn update_from_source(&mut self, path: &NotePath, source: &str);
    fn remove_file(&mut self, path: &NotePath);
    fn rename_file(&mut self, from: &NotePath, to: &NotePath);
    fn search(&self, query: &str) -> Result<Vec<SearchResult>>;
    /// Hide files matching `userIgnoreFilters` ("Excluded files") from
    /// search and the graph.
    fn set_user_ignore_filters(&mut self, _filters: Vec<String>) {}
    fn fuzzy_find(&self, query: &str, limit: usize) -> Vec<(NotePath, Option<String>, i64)>;
    /// [`IndexBackend::fuzzy_find`], optionally including attachments
    /// (`![[` completion).
    fn fuzzy_find_files(
        &self,
        query: &str,
        limit: usize,
        include_attachments: bool,
    ) -> Vec<(NotePath, Option<String>, i64)> {
        let _ = include_attachments;
        self.fuzzy_find(query, limit)
    }
    /// Rename on disk and rewrite links; returns notes whose contents changed.
    fn rename_with_links(
        &mut self,
        vault: &dyn VaultWrite,
        from: &NotePath,
        to: &NotePath,
    ) -> Result<Vec<NotePath>>;
    /// Move a folder and rewrite links; returns notes whose contents changed.
    fn rename_folder_with_links(
        &mut self,
        vault: &dyn VaultWrite,
        from: &str,
        to: &str,
    ) -> Result<Vec<NotePath>> {
        let prefix = format!("{from}/");
        let mut changed = Vec::new();
        for f in self.files() {
            if let Some(rest) = f.as_str().strip_prefix(&prefix) {
                let target = NotePath::join(to, rest)?;
                changed.extend(self.rename_with_links(vault, &f, &target)?);
            }
        }
        Ok(changed)
    }
    /// A layout engine for the graph view.
    fn new_layout(&self, graph: &GraphData) -> Box<dyn LayoutEngine>;
    /// Parse a markdown fragment (embeds, sections).
    fn parse(&self, source: &str) -> ParsedNote {
        oxi_markdown::parse(source)
    }
}

/// [`MetadataCache`] + [`SearchIndex`] from `oxi-index`.
pub struct RealIndex {
    cache: MetadataCache,
    search: SearchIndex,
    ignore: AppConfig,
    pending: Option<startup::Pending>,
    failed: bool,
}

impl RealIndex {
    pub fn build(vault: &dyn VaultRead) -> Result<Self> {
        let cache = MetadataCache::build(vault)?;
        let search = SearchIndex::build(vault, &cache)?;
        Ok(Self {
            cache,
            search,
            ignore: AppConfig::default(),
            pending: None,
            failed: false,
        })
    }

    fn ignored(&self, path: &NotePath) -> bool {
        self.ignore.is_user_ignored(path.as_str())
    }
}

/// `g` without the nodes whose path is `ignored`, edges reindexed.
fn without_ignored(g: GraphData, ignored: impl Fn(&NotePath) -> bool) -> GraphData {
    let mut map = vec![None; g.nodes.len()];
    let mut out = GraphData::default();
    for (i, n) in g.nodes.into_iter().enumerate() {
        if n.path.as_ref().is_some_and(&ignored) {
            continue;
        }
        map[i] = Some(out.nodes.len());
        out.nodes.push(n);
    }
    out.edges = g
        .edges
        .into_iter()
        .filter_map(|e| {
            Some(oxi_core::GraphEdge {
                source: map[e.source]?,
                target: map[e.target]?,
            })
        })
        .collect();
    out
}

impl LinkResolver for RealIndex {
    fn resolve(&self, target: &str, from: &NotePath) -> Option<NotePath> {
        self.cache.resolve(target, from)
    }
}

impl IndexBackend for RealIndex {
    fn indexing(&self) -> bool {
        self.pending.is_some()
    }
    fn poll_index(&mut self, vault: &dyn VaultRead) -> Option<Result<()>> {
        self.finish(vault)
    }
    fn require_complete(&self) -> Result<()> {
        if self.indexing() {
            Err(Error::Other("Wait for indexing to finish".into()))
        } else if self.failed {
            Err(Error::Other(
                "Incomplete index. Reload the vault before renaming.".into(),
            ))
        } else {
            Ok(())
        }
    }
    fn indexed_source(&self, path: &NotePath) -> Option<&str> {
        self.search.source(path)
    }
    fn files(&self) -> Vec<NotePath> {
        self.cache.files()
    }
    fn get(&self, path: &NotePath) -> Option<&ParsedNote> {
        if (self.indexing() || self.failed) && !self.search.contains(path) {
            return None;
        }
        self.cache.get(path)
    }
    fn backlinks(&self, path: &NotePath) -> Vec<Backlink> {
        self.cache.backlinks(path)
    }
    fn unlinked_mentions(&self, _vault: &dyn VaultRead, path: &NotePath) -> Vec<NotePath> {
        self.cache
            .indexed_mentions(&self.search, path)
            .into_iter()
            .map(|(p, _)| p)
            .collect()
    }
    fn outgoing(&self, path: &NotePath) -> Vec<ResolvedLink> {
        self.cache.outgoing(path)
    }
    fn tags(&self) -> BTreeMap<String, usize> {
        self.cache.tags()
    }
    fn properties(&self) -> BTreeMap<String, PropertyInfo> {
        self.cache.properties()
    }
    fn property_values(&self, key: &str) -> BTreeMap<String, usize> {
        self.cache.property_values(key)
    }
    fn files_with_property(&self, key: &str) -> Vec<NotePath> {
        self.cache.files_with_property(key, None)
    }
    fn tag_tree(&self) -> Vec<TagNode> {
        self.cache.tag_tree()
    }
    fn tag_suggestions(&self, prefix: &str, limit: usize) -> Vec<(String, usize)> {
        self.cache.tag_suggestions(prefix, limit)
    }
    fn files_with_tag(&self, tag: &str) -> Vec<NotePath> {
        self.cache.files_with_tag(tag)
    }
    fn graph(&self, options: &GraphOptions) -> GraphData {
        let g = self.cache.graph(options);
        if self.ignore.user_ignore_filters.is_empty() {
            return g;
        }
        without_ignored(g, |p| self.ignored(p))
    }
    fn link_text_for(&self, target: &NotePath, from: &NotePath) -> String {
        self.cache.link_text_for(target, from)
    }
    fn update_file(&mut self, vault: &dyn VaultRead, path: &NotePath) {
        if path.is_markdown()
            && let Ok(src) = vault.read_to_string(path)
        {
            self.update_from_source(path, &src);
        } else if !vault.exists(path) {
            self.remove_file(path);
        } else if !path.is_markdown() {
            self.touch(path);
            self.cache.insert_file(path.clone());
        }
    }
    fn update_from_source(&mut self, path: &NotePath, source: &str) {
        self.touch(path);
        self.cache.update_from_source(path, source);
        self.search.update(path, source);
    }
    fn remove_file(&mut self, path: &NotePath) {
        self.touch(path);
        self.cache.remove_file(path);
        self.search.remove(path);
    }
    fn rename_file(&mut self, from: &NotePath, to: &NotePath) {
        self.touch(from);
        self.touch(to);
        self.cache.rename_file(from, to);
        self.search.rename(from, to);
    }
    fn search(&self, query: &str) -> Result<Vec<SearchResult>> {
        let mut results = self.search.search(query, &self.cache)?;
        results.retain(|r| !self.ignored(&r.path));
        Ok(results)
    }
    fn set_user_ignore_filters(&mut self, filters: Vec<String>) {
        self.ignore.user_ignore_filters = filters;
    }
    fn fuzzy_find(&self, query: &str, limit: usize) -> Vec<(NotePath, Option<String>, i64)> {
        oxi_index::fuzzy_find(&self.cache, query, limit)
    }
    fn fuzzy_find_files(
        &self,
        query: &str,
        limit: usize,
        include_attachments: bool,
    ) -> Vec<(NotePath, Option<String>, i64)> {
        oxi_index::fuzzy_find_with(
            &self.cache,
            query,
            limit,
            oxi_index::FuzzyOptions {
                include_attachments,
            },
        )
    }
    fn rename_with_links(
        &mut self,
        vault: &dyn VaultWrite,
        from: &NotePath,
        to: &NotePath,
    ) -> Result<Vec<NotePath>> {
        self.require_complete()?;
        let changed = oxi_index::rename_with_links(vault, &mut self.cache, from, to)?;
        self.search.rename(from, to);
        for p in &changed {
            if let Ok(src) = vault.read_to_string(p) {
                self.search.update(p, &src);
            }
        }
        Ok(changed)
    }
    fn rename_folder_with_links(
        &mut self,
        vault: &dyn VaultWrite,
        from: &str,
        to: &str,
    ) -> Result<Vec<NotePath>> {
        self.require_complete()?;
        let prefix = format!("{from}/");
        let moved: Vec<NotePath> = self
            .cache
            .files()
            .into_iter()
            .filter(|f| f.as_str().starts_with(&prefix))
            .collect();
        let changed = oxi_index::rename_folder_with_links(vault, &mut self.cache, from, to)?;
        for f in moved {
            if let Some(rest) = f.as_str().strip_prefix(&prefix)
                && let Ok(target) = NotePath::join(to, rest)
            {
                self.search.rename(&f, &target);
            }
        }
        for p in &changed {
            if let Ok(src) = vault.read_to_string(p) {
                self.search.update(p, &src);
            }
        }
        Ok(changed)
    }
    fn new_layout(&self, graph: &GraphData) -> Box<dyn LayoutEngine> {
        Box::new(ForceEngine(ForceLayout::new(graph, ForceParams::default())))
    }
}

// ---------------------------------------------------------------------------
// Graph layout
// ---------------------------------------------------------------------------

/// Layout simulation used by the graph view.
pub trait LayoutEngine {
    /// Advance; returns kinetic energy.
    fn step(&mut self, graph: &GraphData, dt: f32) -> f32;
    fn positions(&self) -> &[Vec2];
    fn pin(&mut self, node: usize, position: Option<Vec2>);
    /// Keep positions of surviving nodes after the graph changed.
    fn sync(&mut self, old: &GraphData, new: &GraphData);
    fn hit_test(&self, point: Vec2, radius: f32) -> Option<usize>;
    fn bounds(&self) -> (Vec2, Vec2);
    /// Wake the simulation up (after a drag or a graph change).
    fn reheat(&mut self, _alpha: f32) {}
    /// Change the forces (graph settings sliders).
    fn set_params(&mut self, _params: ForceParams) {}
}

/// [`ForceLayout`] from `oxi-graph`.
pub struct ForceEngine(pub ForceLayout);

impl LayoutEngine for ForceEngine {
    fn step(&mut self, graph: &GraphData, dt: f32) -> f32 {
        self.0.step(graph, dt)
    }
    fn positions(&self) -> &[Vec2] {
        self.0.positions()
    }
    fn pin(&mut self, node: usize, position: Option<Vec2>) {
        self.0.pin(node, position);
    }
    fn sync(&mut self, old: &GraphData, new: &GraphData) {
        self.0.sync(old, new);
    }
    fn hit_test(&self, point: Vec2, radius: f32) -> Option<usize> {
        self.0.hit_test(point, radius)
    }
    fn bounds(&self) -> (Vec2, Vec2) {
        self.0.bounds()
    }
    fn reheat(&mut self, alpha: f32) {
        self.0.reheat(alpha);
    }
    fn set_params(&mut self, params: ForceParams) {
        self.0.params = params;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_vault_folders_and_dedup() {
        let v = MemVault::with_files("t", [("a/b/c.md", "x"), ("d.md", "")]);
        assert_eq!(v.list_folders().unwrap(), vec!["a", "a/b"]);
        let p = v.create_note("", "d", "").unwrap();
        assert_eq!(p.as_str(), "d 1.md");
        v.delete_folder("a").unwrap();
        assert!(!v.exists(&NotePath::new("a/b/c.md").unwrap()));
    }

    #[test]
    fn mem_vault_binary_and_events() {
        let mut v = MemVault::new("t");
        let img = NotePath::new("img.png").unwrap();
        v.add_binary(&img, vec![1, 2, 3]);
        assert_eq!(v.read_bytes(&img).unwrap(), vec![1, 2, 3]);
        assert_eq!(v.list_files().unwrap(), vec![img.clone()]);
        let n = NotePath::new("n.md").unwrap();
        v.external_write(&n, "hi").unwrap();
        assert_eq!(v.poll_events(), vec![VaultEvent::Created(n)]);
        assert!(v.poll_events().is_empty());
    }

    #[test]
    fn excluded_files_hidden_from_search_and_graph() {
        let v = MemVault::with_files(
            "t",
            [
                ("Archive/old.md", "rust [[keep]]"),
                ("keep.md", "rust [[Archive/old]]"),
            ],
        );
        let mut idx = RealIndex::build(&v).unwrap();
        assert_eq!(idx.search("rust").unwrap().len(), 2);
        idx.set_user_ignore_filters(vec!["Archive/".into()]);
        let hits = idx.search("rust").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path.as_str(), "keep.md");
        let g = idx.graph(&GraphOptions::default());
        assert!(g.nodes.iter().all(|n| n.id != "Archive/old.md"));
        assert!(
            g.edges
                .iter()
                .all(|e| e.source < g.nodes.len() && e.target < g.nodes.len())
        );
        idx.set_user_ignore_filters(Vec::new());
        assert_eq!(idx.search("rust").unwrap().len(), 2);
    }
}
