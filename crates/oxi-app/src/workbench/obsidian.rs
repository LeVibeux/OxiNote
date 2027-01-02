//! Import the last document, never the sidebar leaves or Obsidian's layout.
use oxi_core::NotePath;
use serde_json::Value;

use super::{AppState, OpenIn, SavedLeaf};

fn leaves<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
    if node["type"] == "leaf" {
        out.push(node);
    } else if let Some(children) = node["children"].as_array() {
        let current = node["currentTab"].as_u64().unwrap_or(0) as usize;
        if let Some(selected) = children.get(current) {
            leaves(selected, out);
        }
        for (i, child) in children.iter().enumerate() {
            if i != current {
                leaves(child, out);
            }
        }
    }
}

impl AppState {
    pub(super) fn restore_obsidian(&mut self) -> bool {
        let Some(json) = self
            .vault
            .read_config_file("workspace.json")
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        else {
            return false;
        };
        let mut docs = Vec::new();
        leaves(&json["main"], &mut docs);
        if let Some(active) = json["active"].as_str()
            && let Some(i) = docs.iter().position(|leaf| leaf["id"] == active)
        {
            docs[..=i].rotate_right(1);
        }
        for doc in docs {
            if !matches!(
                doc["state"]["type"].as_str(),
                Some("markdown" | "pdf" | "image" | "file")
            ) {
                continue;
            }
            if let Ok(leaf) = serde_json::from_value::<SavedLeaf>(doc.clone())
                && self.restore_leaf(&leaf).is_some()
            {
                self.sync_active_from_layout();
                if let Some(p) = self.active_note().cloned() {
                    self.recent_files.insert(0, p);
                }
                return true;
            }
        }
        if let Some(files) = json["lastOpenFiles"].as_array() {
            for name in files.iter().filter_map(Value::as_str) {
                if let Ok(p) = NotePath::new(name)
                    && p.is_markdown()
                    && self.files.binary_search(&p).is_ok()
                {
                    self.open(&p, OpenIn::CurrentTab);
                    return true;
                }
            }
        }
        false
    }
}
