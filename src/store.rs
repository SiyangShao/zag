//! Per-zellij-session state on disk: pane records (aliases, agent info) and mailboxes.
//!
//! ~/.local/state/zag/<session>/
//!   lock
//!   panes/terminal_<id>.json
//!   mail/terminal_<id>/<nanos>-<from>.json

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PaneRecord {
    #[serde(default)]
    pub aliases: Vec<String>,
    pub kind: Option<String>,
    pub worktree: Option<String>,
    pub agent_session_id: Option<String>,
    pub last_message: Option<String>,
    /// "boss" or "worker"; None for panes that only joined via `zag name`.
    #[serde(default)]
    pub role: Option<String>,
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
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Mail {
    pub from: String,
    pub from_alias: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub body: String,
    pub ts: u128,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub notified: u32,
    #[serde(skip)]
    pub path: PathBuf,
}

impl Mail {
    pub fn render(&self) -> String {
        let from = match &self.from_alias {
            Some(a) => format!("{a} ({})", self.from),
            None => self.from.clone(),
        };
        format!("[{}] from {from}:\n{}", self.kind, self.body)
    }
}

pub struct Store {
    root: PathBuf,
}

/// Held while it lives; dropping it releases the flock.
pub struct Lock(#[allow(dead_code)] File);

fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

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
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .context("no HOME")?;
        let root = base.join("zag").join(session);
        fs::create_dir_all(root.join("panes"))?;
        fs::create_dir_all(root.join("mail"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Exclusive lock over the whole session store; every check-and-mark runs under it.
    pub fn lock(&self) -> Result<Lock> {
        let f = File::options().create(true).truncate(false).write(true).open(self.root.join("lock"))?;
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

    /// Give `key` the alias, taking it away from any other pane.
    pub fn set_alias(&self, key: &str, alias: &str) -> Result<()> {
        for (k, mut rec) in self.panes()? {
            if k != key && rec.aliases.iter().any(|a| a == alias) {
                rec.aliases.retain(|a| a != alias);
                self.save_pane(&k, &rec)?;
            }
        }
        let mut rec = self.pane(key)?;
        if !rec.aliases.iter().any(|a| a == alias) {
            rec.aliases.push(alias.to_string());
        }
        self.save_pane(key, &rec)
    }

    pub fn alias_of(&self, key: &str) -> Option<String> {
        self.pane(key).ok().and_then(|r| r.aliases.first().cloned())
    }

    /// `terminal_3`, `3`, or an alias.
    pub fn resolve(&self, target: &str) -> Result<String> {
        if let Some(k) = crate::zellij::pane_key(target) {
            return Ok(k);
        }
        for (k, rec) in self.panes()? {
            if rec.aliases.iter().any(|a| a == target) {
                return Ok(k);
            }
        }
        bail!("no pane named {target:?} (see `zag ls`)")
    }

    /// The pane whose alias is `name`, with its record.
    pub fn by_alias(&self, name: &str) -> Result<(String, PaneRecord)> {
        self.panes()?
            .into_iter()
            .find(|(_, r)| r.aliases.iter().any(|a| a == name))
            .with_context(|| format!("no pane named {name:?} (see `zag ls`)"))
    }

    /// Forget a pane entirely: its record and its mailbox.
    pub fn remove_pane(&self, key: &str) -> Result<()> {
        let _ = fs::remove_file(self.pane_path(key));
        let _ = fs::remove_dir_all(self.mail_dir(key));
        Ok(())
    }

    fn mail_dir(&self, key: &str) -> PathBuf {
        self.root.join("mail").join(key)
    }

    pub fn post(&self, to: &str, from: &str, kind: &str, body: &str) -> Result<()> {
        let dir = self.mail_dir(to);
        fs::create_dir_all(&dir)?;
        let mail = Mail {
            from: from.into(),
            from_alias: self.alias_of(from),
            kind: kind.into(),
            body: body.into(),
            ts: now_nanos(),
            read: false,
            notified: 0,
            path: PathBuf::new(),
        };
        write_atomic(&dir.join(format!("{}-{from}.json", mail.ts)), &mail)
    }

    pub fn unread(&self, key: &str) -> Result<Vec<Mail>> {
        let dir = self.mail_dir(key);
        let mut out = vec![];
        let Ok(rd) = fs::read_dir(&dir) else { return Ok(out) };
        for e in rd {
            let p = e?.path();
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let mut m: Mail = serde_json::from_slice(&fs::read(&p)?)?;
            if !m.read {
                m.path = p;
                out.push(m);
            }
        }
        out.sort_by_key(|m| m.ts);
        Ok(out)
    }

    pub fn update(&self, m: &Mail) -> Result<()> {
        write_atomic(&m.path, m)
    }

    pub fn log(&self, line: &str) {
        use std::io::Write;
        if let Ok(mut f) = File::options().create(true).append(true).open(self.root.join("zag.log")) {
            let _ = writeln!(f, "{} {line}", now_nanos() / 1_000_000);
        }
    }
}
