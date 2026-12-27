//! Durable per-zellij-session records of zag's agent panes (worktree, base, ...).
//! Messages and live status live in the plugin; this is only what must survive it.
//!
//! ~/.local/state/zag/<session>/
//!   lock
//!   panes/terminal_<id>.json
//!   prompts/terminal_<id>/GEMINI.md

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PaneRecord {
    #[serde(default)]
    pub aliases: Vec<String>,
    pub kind: Option<String>,
    /// The profile it was started with, as `zag ls` shows it: `neon(agy gemini-4-neon/high)`.
    #[serde(default)]
    pub profile: Option<String>,
    /// "boss" or "worker".
    #[serde(default)]
    pub role: Option<String>,
    pub worktree: Option<String>,
    /// The _env command remains in Zellij's terminal_command after exec.
    #[serde(default)]
    pub launch_socket: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Worker only: who dispatched it, the main checkout, and where it branched from.
    #[serde(default)]
    pub boss: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub merged: bool,
    /// Hash of the patch `zag merge` applied, so `zag rm` can tell if the worker changed more since.
    #[serde(default)]
    pub merged_patch: Option<u64>,
}

pub struct Store {
    root: PathBuf,
}

/// Held while it lives; dropping it releases the flock.
pub struct Lock(#[allow(dead_code)] File);

fn write_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

impl Store {
    pub fn open(session: &str) -> Result<Self> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .context("no HOME")?;
        let root = base.join("zag").join(session);
        fs::create_dir_all(root.join("panes"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn lock(&self) -> Result<Lock> {
        let f = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("lock"))?;
        f.lock()?;
        Ok(Lock(f))
    }

    fn pane_path(&self, key: &str) -> PathBuf {
        self.root.join("panes").join(format!("{key}.json"))
    }

    pub fn pane(&self, key: &str) -> Result<PaneRecord> {
        match fs::read(self.pane_path(key)) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PaneRecord::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save_pane(&self, key: &str, rec: &PaneRecord) -> Result<()> {
        write_atomic(&self.pane_path(key), rec)
    }

    pub fn panes(&self) -> Result<Vec<(String, PaneRecord)>> {
        let mut out = vec![];
        for e in fs::read_dir(self.root.join("panes"))? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "json") {
                let key = p.file_stem().unwrap().to_string_lossy().into_owned();
                out.push((key.clone(), self.pane(&key)?));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Release the alias from other panes before registering a new agent.
    pub fn release_alias(&self, key: &str, alias: &str) -> Result<()> {
        for (k, mut rec) in self.panes()? {
            if k != key && rec.aliases.iter().any(|a| a == alias) {
                rec.aliases.retain(|a| a != alias);
                self.save_pane(&k, &rec)?;
            }
        }
        Ok(())
    }

    pub fn alias_of(&self, key: &str) -> Option<String> {
        self.pane(key).ok().and_then(|r| r.aliases.first().cloned())
    }

    /// The pane whose alias is `name`, with its record.
    pub fn by_alias(&self, name: &str) -> Result<(String, PaneRecord)> {
        self.panes()?
            .into_iter()
            .find(|(_, r)| r.aliases.iter().any(|a| a == name))
            .with_context(|| format!("no pane named {name:?} (see `zag ls`)"))
    }

    pub fn prompt_dir(&self, key: &str) -> PathBuf {
        self.root.join("prompts").join(key)
    }

    /// Write `GEMINI.md` into this pane's prompt directory (creating it and overwriting any
    /// previous copy), returning the directory path for `agy --add-dir`.
    pub fn write_prompt(&self, key: &str, content: &str) -> Result<PathBuf> {
        let dir = self.prompt_dir(key);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("GEMINI.md"), content)?;
        Ok(dir.canonicalize().unwrap_or(dir))
    }

    pub fn remove_pane(&self, key: &str) -> Result<()> {
        let _ = fs::remove_file(self.pane_path(key));
        let _ = fs::remove_dir_all(self.prompt_dir(key));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_write_overwrite_and_remove() {
        let root = std::env::temp_dir().join(format!("zag-store-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("panes")).unwrap();
        let store = Store { root: root.clone() };

        store
            .save_pane("terminal_1", &PaneRecord::default())
            .unwrap();
        let dir = store.write_prompt("terminal_1", "v1").unwrap();
        assert_eq!(fs::read_to_string(dir.join("GEMINI.md")).unwrap(), "v1");
        let dir2 = store.write_prompt("terminal_1", "v2").unwrap();
        assert_eq!(dir, dir2);
        assert_eq!(fs::read_to_string(dir.join("GEMINI.md")).unwrap(), "v2");

        store.remove_pane("terminal_1").unwrap();
        assert!(!store.pane_path("terminal_1").exists());
        assert!(!store.prompt_dir("terminal_1").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
