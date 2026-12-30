//! Profiles: which agent CLI an agent runs, and with what model, effort and extra arguments.
//!
//! Layers, later ones override earlier ones: the built-in defaults (src/default-config.toml) <
//! the user's `$XDG_CONFIG_HOME/zag/config.toml` < the repo's `<main checkout>/.zag/config.toml`
//! < command-line flags. zag never checks model or effort names: models change too fast, and the
//! CLIs say what they accept.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT: &str = include_str!("default-config.toml");
/// The agent CLIs zag knows how to start. Which of them it may start is `agents` in the config.
pub const AGENTS: [&str; 3] = ["codex", "agy", "claude"];
/// The profile that says which model codex runs, also when only `--agent codex` was asked for.
const CODEX_PROFILE: &str = "astra";
/// Who answers workers' confirmation prompts: the boss (it may also hand one to the user), or only
/// the user.
pub const APPROVALS: &[&str] = &["boss", "user"];
/// Whether `zag new` gives a worktree copy-on-write clones of the checkout's gitignored files
/// (build caches), where the filesystem can clone: "auto", or never: "off".
pub const CLONE: &[&str] = &["auto", "off"];
const BUILTIN: &str = "built-in";

/// One layer as written. `None` means "not set here"; `Some("")` clears the field.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    boss: Option<String>,
    worker: Option<String>,
    agents: Option<Vec<String>>,
    pass_env: Option<Vec<String>>,
    approvals: Option<String>,
    clone: Option<String>,
    clone_exclude: Option<Vec<String>>,
    #[serde(default)]
    profiles: BTreeMap<String, RawProfile>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    args: Option<Vec<String>>,
    use_for: Option<String>,
}

/// A resolved profile: what `zag _run` needs to start the agent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub agent: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub use_for: Option<String>,
    /// The layers that defined it, earliest first.
    #[serde(skip)]
    pub sources: Vec<String>,
}

impl Profile {
    /// `neon(agy gemini-4-neon/high)`, for `zag ls` and messages.
    pub fn label(&self) -> String {
        let mut s = format!("{}({}", self.name, self.agent);
        if let Some(m) = &self.model {
            s.push(' ');
            s.push_str(m);
        }
        if let Some(e) = &self.effort {
            s.push_str(if self.model.is_some() {
                "/"
            } else {
                " effort="
            });
            s.push_str(e);
        }
        s.push(')');
        s
    }

    pub fn has_codex_profile(&self) -> bool {
        self.args
            .iter()
            .any(|a| a.starts_with("-p") || a == "--profile" || a.starts_with("--profile="))
    }

    /// Interactive Codex takes one named profile and has no --effort. Keep the legacy
    /// override when the caller already selected a profile or the name isn't portable.
    fn codex_effort_profile(&self) -> Option<String> {
        let effort = self.effort.as_deref()?;
        if self.agent != "codex"
            || self.has_codex_profile()
            || effort.is_empty()
            || !effort
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        Some(format!("zag-effort-{effort}"))
    }

    pub fn prepare_codex_effort(&self) -> Result<()> {
        if let Some(name) = self.codex_effort_profile() {
            let home = std::env::var_os("CODEX_HOME")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
                .context("neither CODEX_HOME nor HOME is set")?;
            let path = home.join(format!("{name}.config.toml"));
            ensure_effort_file(&path, self.effort.as_deref().unwrap())
                .with_context(|| format!("preparing {}", path.display()))?;
        }
        Ok(())
    }

    /// Model, effort and any additional profile arguments.
    pub fn launch_args(&self) -> Vec<String> {
        let mut v = vec![];
        if let Some(m) = &self.model {
            v.extend(["--model".to_string(), m.clone()]);
        }
        if let Some(e) = &self.effort {
            if let Some(name) = self.codex_effort_profile() {
                v.extend(["--profile".to_string(), name]);
            } else if self.agent == "codex" {
                let e = toml_str(e);
                v.extend(["-c".to_string(), format!("model_reasoning_effort={e}")]);
            } else {
                v.extend(["--effort".to_string(), e.clone()]);
            }
        }
        v.extend(self.args.iter().cloned());
        v
    }
}

/// Publish only complete profiles. On first use, let a concurrent creator win
/// and check its file before deciding whether to replace it.
fn write_effort_file(path: &Path, content: &str, replace: bool) -> std::io::Result<()> {
    use std::fs;
    use std::io::Write;

    let (fd, tmp) = nix::unistd::mkstemp(&path.with_file_name(".zag-effort-XXXXXX"))?;
    let result = fs::File::from(fd)
        .write_all(content.as_bytes())
        .and_then(|_| {
            if replace {
                fs::rename(&tmp, path)
            } else {
                fs::hard_link(&tmp, path)
            }
        });
    if !replace || result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Codex can save the interactive model and effort in the active profile.
/// Restore zag's effort and let --model (or the user's default) pick the model.
fn ensure_effort_file(path: &Path, effort: &str) -> Result<()> {
    use std::fs;
    use std::io::ErrorKind;

    if !path.try_exists()? {
        fs::create_dir_all(path.parent().unwrap())?;
        let content = format!("model_reasoning_effort = {}\n", toml_str(effort));
        match write_effort_file(path, &content, false) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    if !path.symlink_metadata()?.is_file() {
        bail!("expected a regular Codex profile file");
    }
    let mut profile = fs::read_to_string(path)?
        .parse::<toml::Table>()
        .map_err(|_| anyhow::anyhow!("existing Codex profile is not valid TOML"))?;
    let saved = profile
        .get("model_reasoning_effort")
        .and_then(toml::Value::as_str)
        .context("expected a string model_reasoning_effort in the existing Codex profile")?;
    for (key, value) in &profile {
        match key.as_str() {
            "model" if value.is_str() => {}
            "model_reasoning_effort" | "tui" | "notice" => {}
            _ => {
                bail!("refusing to replace a Codex effort profile with unexpected setting {key:?}")
            }
        }
    }
    if saved == effort && !profile.contains_key("model") {
        return Ok(());
    }
    profile.remove("model");
    profile.insert("model_reasoning_effort".into(), effort.into());
    write_effort_file(path, &toml::to_string(&profile)?, true)?;
    Ok(())
}

/// How the CR-reply signature reads for an agent.
pub fn signature(agent: &str) -> &'static str {
    match agent {
        "agy" => "gemini",
        "codex" => "codex",
        _ => "claude",
    }
}

/// `s` as a TOML string, for codex's `-c key=value`. JSON's escapes are all valid TOML ones.
pub fn toml_str(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

#[derive(Debug, Clone)]
pub struct Config {
    pub boss: String,
    pub worker: String,
    /// The agent CLIs zag may start; profiles of any other are disabled.
    pub agents: Vec<String>,
    /// Extra shell variables forwarded by name when launching a boss or worker.
    pub pass_env: Vec<String>,
    /// The layer `agents` comes from.
    agents_src: String,
    /// One of `APPROVALS`.
    pub approvals: String,
    /// One of `CLONE`.
    pub clone: String,
    /// Gitignored entries `clone = "auto"` never copies (patterns for `excluded`).
    pub clone_exclude: Vec<String>,
    pub profiles: BTreeMap<String, Profile>,
    /// Every layer looked at, built-in first, with whether it exists.
    pub layers: Vec<(String, bool)>,
}

/// Command-line overrides for picking a profile.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub profile: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

fn check_agent(agent: &str, what: &str) -> Result<()> {
    if !AGENTS.contains(&agent) {
        bail!(
            "{what}: unknown agent {agent:?} (expected one of: {})",
            AGENTS.join(", ")
        );
    }
    Ok(())
}

/// `$XDG_CONFIG_HOME/zag/config.toml`, else `~/.config/zag/config.toml`.
pub fn user_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("zag").join("config.toml"))
}

/// The main checkout of the repo `dir` is in, also from inside a linked worktree.
pub fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let git = |args: &[&str]| crate::git::git(dir, args).ok().map(PathBuf::from);
    let common = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    if common.file_name().is_some_and(|n| n == ".git") {
        return common.parent().map(Path::to_path_buf);
    }
    // A submodule or a separate git dir: the common dir is not inside the checkout.
    git(&["rev-parse", "--show-toplevel"])
}

pub fn project_path(main: &Path) -> PathBuf {
    main.join(".zag").join("config.toml")
}

impl Config {
    /// Built-in defaults, then the user's and the repo's config files (for the repo `dir` is in).
    pub fn load(dir: &Path) -> Result<Config> {
        let mut paths = vec![];
        paths.extend(user_path());
        paths.extend(main_checkout(dir).map(|m| project_path(&m)));
        let mut layers = vec![(BUILTIN.to_string(), Some(DEFAULT.to_string()))];
        for p in paths {
            let text = match std::fs::read_to_string(&p) {
                Ok(t) => Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
            };
            layers.push((p.display().to_string(), text));
        }
        Config::from_layers(&layers)
    }

    /// Merge layers given as (source, TOML text or None if absent), earliest first.
    pub fn from_layers(layers: &[(String, Option<String>)]) -> Result<Config> {
        let mut c = Config {
            boss: String::new(),
            worker: String::new(),
            agents: vec![],
            pass_env: vec![],
            agents_src: String::new(),
            approvals: String::new(),
            clone: String::new(),
            clone_exclude: vec![],
            profiles: BTreeMap::new(),
            layers: vec![],
        };
        let mut boss_src = String::new();
        let mut worker_src = String::new();
        for (source, text) in layers {
            c.layers.push((source.clone(), text.is_some()));
            let Some(text) = text else { continue };
            let raw: RawConfig =
                toml::from_str(text).with_context(|| format!("parsing {source}"))?;
            if let Some(b) = raw.boss {
                c.boss = b;
                boss_src = source.clone();
            }
            if let Some(w) = raw.worker {
                c.worker = w;
                worker_src = source.clone();
            }
            if let Some(a) = raw.agents {
                for x in &a {
                    check_agent(x, &format!("agents in {source}"))?;
                }
                c.agents = a;
                c.agents_src = source.clone();
            }
            if let Some(names) = raw.pass_env {
                for name in &names {
                    if name.is_empty()
                        || !name.bytes().enumerate().all(|(i, b)| {
                            b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
                        })
                    {
                        bail!(
                            "pass_env in {source}: expected an environment variable name, not a value or pattern"
                        );
                    }
                }
                c.pass_env = names;
            }
            if let Some(a) = raw.approvals {
                if !APPROVALS.contains(&a.as_str()) {
                    bail!(
                        "approvals = {a:?} in {source}: expected one of: {}",
                        APPROVALS.join(", ")
                    );
                }
                c.approvals = a;
            }
            if let Some(m) = raw.clone {
                if !CLONE.contains(&m.as_str()) {
                    bail!(
                        "clone = {m:?} in {source}: expected one of: {}",
                        CLONE.join(", ")
                    );
                }
                c.clone = m;
            }
            if let Some(x) = raw.clone_exclude {
                c.clone_exclude = x;
            }
            for (name, rp) in raw.profiles {
                c.merge_profile(&name, rp, source)?;
            }
        }
        for (key, name, src) in [
            ("boss", &c.boss, &boss_src),
            ("worker", &c.worker, &worker_src),
        ] {
            if !c.profiles.contains_key(name) {
                bail!("{key} = {name:?} (set in {src}): {}", c.unknown(name));
            }
        }
        Ok(c)
    }

    fn merge_profile(&mut self, name: &str, rp: RawProfile, source: &str) -> Result<()> {
        let what = format!("[profiles.{name}] in {source}");
        if let Some(a) = &rp.agent {
            check_agent(a, &what)?;
        }
        let p = match self.profiles.get_mut(name) {
            // Same agent (or unsaid): field by field.
            Some(p) if rp.agent.as_ref().is_none_or(|a| *a == p.agent) => {
                p.sources.push(source.to_string());
                p
            }
            // A new profile, or another agent: nothing carries over.
            _ => {
                let agent = rp
                    .agent
                    .clone()
                    .with_context(|| format!("{what}: no agent (one of: {})", AGENTS.join(", ")))?;
                let p = Profile {
                    name: name.to_string(),
                    agent,
                    sources: vec![source.to_string()],
                    ..Default::default()
                };
                self.profiles.insert(name.to_string(), p);
                self.profiles.get_mut(name).unwrap()
            }
        };
        if let Some(m) = rp.model {
            p.model = non_empty(m);
        }
        if let Some(e) = rp.effort {
            p.effort = non_empty(e);
        }
        if let Some(a) = rp.args {
            p.args = a;
        }
        if let Some(u) = rp.use_for {
            p.use_for = non_empty(u);
        }
        Ok(())
    }

    fn unknown(&self, name: &str) -> String {
        let names: Vec<&str> = self
            .profiles
            .values()
            .filter(|p| self.enabled(&p.agent))
            .map(|p| p.name.as_str())
            .collect();
        format!(
            "no profile named {name:?} (available: {})",
            names.join(", ")
        )
    }

    pub fn enabled(&self, agent: &str) -> bool {
        self.agents.iter().any(|a| a == agent)
    }

    fn check_enabled(&self, p: &Profile) -> Result<()> {
        if !self.enabled(&p.agent) {
            bail!(
                "profile {:?} runs {}, which is disabled (agents = {:?} in {}); to enable it, add {:?} to `agents` in the config",
                p.name,
                p.agent,
                self.agents,
                self.agents_src,
                p.agent
            );
        }
        Ok(())
    }

    /// `agent` with nothing else: its CLI's own defaults. Except codex, whose own default may be an
    /// older model than the one zag is meant to run: it gets the model and effort of the `astra`
    /// profile.
    fn bare(&self, name: &str, agent: &str) -> Profile {
        let like = (agent == "codex")
            .then(|| self.profiles.get(CODEX_PROFILE))
            .flatten()
            .filter(|p| p.agent == agent);
        Profile {
            name: name.to_string(),
            agent: agent.to_string(),
            model: like.and_then(|p| p.model.clone()),
            effort: like.and_then(|p| p.effort.clone()),
            ..Default::default()
        }
    }

    pub fn get(&self, name: &str) -> Result<&Profile> {
        self.profiles.get(name).with_context(|| self.unknown(name))
    }

    /// The profile to start an agent with: `-p`, else the default (`self.boss` / `self.worker`,
    /// passed in), then `--agent` / `--model` / `--effort` on top.
    pub fn resolve(&self, default: &str, o: &Overrides) -> Result<Profile> {
        if let Some(a) = &o.agent {
            check_agent(a, "--agent")?;
        }
        let mut p = match (&o.profile, &o.agent) {
            (Some(name), _) => self.get(name)?.clone(),
            (None, Some(agent)) if *agent != self.get(default)?.agent => {
                // Only the agent was asked for: its CLI's own defaults, not another agent's model.
                self.bare(agent, agent)
            }
            (None, _) => self.get(default)?.clone(),
        };
        let mut changed = false;
        if let Some(a) = &o.agent
            && *a != p.agent
        {
            // Model names and flags of one CLI mean nothing to another.
            p = Profile {
                sources: p.sources,
                ..self.bare(&p.name, a)
            };
            changed = true;
        }
        if let Some(m) = &o.model {
            p.model = non_empty(m.clone());
            changed = true;
        }
        if let Some(e) = &o.effort {
            p.effort = non_empty(e.clone());
            changed = true;
        }
        if changed {
            p.sources.push("command line".into());
        }
        self.check_enabled(&p)?;
        Ok(p)
    }

    /// `zag profiles`.
    pub fn describe(&self) -> String {
        let mut out = String::from("config:\n");
        for (src, exists) in &self.layers {
            out.push_str(&format!(
                "  {src}{}\n",
                if *exists { "" } else { " (not found)" }
            ));
        }
        out.push_str(&format!(
            "boss: {}    worker (default for `zag new`): {}\n",
            self.boss, self.worker
        ));
        out.push_str(&format!(
            "agents (CLIs zag may start): {}\n",
            self.agents.join(", ")
        ));
        out.push_str(&format!("pass_env: {:?}\n", self.pass_env));
        out.push_str(&format!(
            "approvals (who answers workers' confirmation prompts): {}\n",
            self.approvals
        ));
        out.push_str(&format!(
            "clone (CoW-clone gitignored build caches into new worktrees): {}\n",
            self.clone
        ));
        let x = if self.clone_exclude.is_empty() {
            "(none)".to_string()
        } else {
            self.clone_exclude.join(" ")
        };
        out.push_str(&format!("clone_exclude (never cloned): {x}\n\n"));
        for p in self.profiles.values() {
            let mut marks = vec![];
            if p.name == self.boss {
                marks.push("boss");
            }
            if p.name == self.worker {
                marks.push("worker");
            }
            let marks = if !self.enabled(&p.agent) {
                format!("  [disabled: {} not in agents]", p.agent)
            } else if marks.is_empty() {
                String::new()
            } else {
                format!("  [default {}]", marks.join(", "))
            };
            out.push_str(&format!(
                "{:<12} {:<7} model={:<20} effort={:<8}{marks}\n",
                p.name,
                p.agent,
                p.model.as_deref().unwrap_or("-"),
                p.effort.as_deref().unwrap_or("-"),
            ));
            if !p.args.is_empty() {
                out.push_str(&format!("    args: {}\n", shell_words(&p.args)));
            }
            if let Some(u) = &p.use_for {
                out.push_str(&format!("    use for: {u}\n"));
            }
            out.push_str(&format!("    from: {}\n", p.sources.join(", ")));
        }
        out
    }

    /// The profile table for the boss prompt (markdown): only what it can start.
    pub fn worker_table(&self) -> String {
        let mut out =
            String::from("| profile | agent | model | effort | 用途 |\n|---|---|---|---|---|\n");
        for p in self.profiles.values().filter(|p| self.enabled(&p.agent)) {
            let name = if p.name == self.worker {
                format!("`{}`（默认）", p.name)
            } else {
                format!("`{}`", p.name)
            };
            out.push_str(&format!(
                "| {name} | {} | {} | {} | {} |\n",
                p.agent,
                p.model.as_deref().unwrap_or("（CLI 默认）"),
                p.effort.as_deref().unwrap_or("（CLI 默认）"),
                p.use_for.as_deref().unwrap_or("").replace('|', "\\|"),
            ));
        }
        out
    }
}

/// Whether the entry `rel` (a path relative to the checkout, as `git ls-files` lists it, without
/// a trailing `/`) matches one of `patterns`, the way .gitignore patterns match: trailing `/`
/// dropped; a pattern still holding a `/` is anchored at the top (a leading `/` dropped) and
/// matches `rel` or any directory above it; one without matches any component of `rel`.
/// `*` matches any run of bytes but `/`, `?` any one byte but `/`; nothing else is special.
pub fn excluded(patterns: &[String], rel: &[u8]) -> bool {
    let components = || rel.split(|&b| b == b'/');
    let prefixes = || {
        rel.iter()
            .enumerate()
            .filter(|(_, b)| **b == b'/')
            .map(|(i, _)| &rel[..i])
            .chain([rel])
    };
    patterns.iter().any(|p| {
        let mut p = p.as_bytes();
        while let Some(q) = p.strip_suffix(b"/") {
            p = q;
        }
        if p.is_empty() {
            false
        } else if p.contains(&b'/') {
            let p = p.strip_prefix(b"/").unwrap_or(p);
            prefixes().any(|s| glob(p, s))
        } else {
            components().any(|c| glob(p, c))
        }
    })
}

/// `*` and `?` matching, neither crossing `/`. Iterative: on a mismatch only the last `*` takes
/// one more byte, which is enough (an earlier `*` could only take bytes the last one can).
fn glob(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0, 0);
    // The last `*` seen, and where in `s` its match ends so far.
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, si));
            pi += 1;
        } else if pi < p.len() && (p[pi] == s[si] || (p[pi] == b'?' && s[si] != b'/')) {
            pi += 1;
            si += 1;
        } else if let Some((sp, end)) = star
            && s[end] != b'/'
        {
            // That `*` cannot take a `/`, and no earlier one could take it either.
            star = Some((sp, end + 1));
            pi = sp + 1;
            si = end + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&b| b == b'*')
}

fn shell_words(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_=./:,@+".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `zag config init [--project]`: write the built-in defaults where they can be edited.
/// Never overwrites anything.
pub fn init(project: bool) -> Result<()> {
    use std::io::Write;
    let path = if project {
        let main = main_checkout(Path::new(".")).context("--project: not inside a git repo")?;
        project_path(&main)
    } else {
        user_path().context("no HOME")?
    };
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut f = match std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("{} already exists; not touching it", path.display())
        }
        Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
    };
    f.write_all(DEFAULT.as_bytes())?;
    println!("wrote {}", path.display());
    if project {
        // Keep .zag/ out of git without touching the repo's own .gitignore.
        let ignore = dir.join(".gitignore");
        match std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(&ignore)
        {
            Ok(mut f) => {
                f.write_all(b"*\n")?;
                println!("wrote {}", ignore.display());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", ignore.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layers(texts: &[&str]) -> Result<Config> {
        let mut l = vec![(BUILTIN.to_string(), Some(DEFAULT.to_string()))];
        for (i, t) in texts.iter().enumerate() {
            l.push((format!("layer{i}"), Some(t.to_string())));
        }
        Config::from_layers(&l)
    }

    /// A layer that enables every agent, claude included.
    const ALL: &str = "agents = [\"codex\", \"agy\", \"claude\"]\n";

    fn ov(
        profile: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Overrides {
        let s = |x: Option<&str>| x.map(String::from);
        Overrides {
            profile: s(profile),
            agent: s(agent),
            model: s(model),
            effort: s(effort),
        }
    }

    #[test]
    fn codex_effort_files_are_shared_and_repair_saved_model_choices() {
        use std::fs;

        let dir = nix::unistd::mkdtemp("/tmp/zag-effort-test-XXXXXX").unwrap();
        let path = dir.join("zag-effort-high.config.toml");
        let launch = || {
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| ensure_effort_file(&path, "high").unwrap());
                }
            });
        };
        let expected = "model_reasoning_effort = \"high\"\n";
        launch();
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        let saved = "model_reasoning_effort = \"persistent\"\nmodel = \"gpt-6.3-astra\"\n";
        fs::write(&path, saved).unwrap();
        let old = dir.join("old");
        fs::hard_link(&path, &old).unwrap();
        launch();
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(fs::read_to_string(&old).unwrap(), saved);

        let updated = "model_reasoning_effort = 'high'\n\
                       [tui]\nscreen_reader_detection_done = true\n\
                       [notice]\nhide = true\n";
        fs::write(&path, updated).unwrap();
        ensure_effort_file(&path, "high").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), updated);
        for changed in [
            updated.replace("high", "low"),
            format!("model = 'mine'\n{updated}"),
        ] {
            fs::write(&path, changed).unwrap();
            ensure_effort_file(&path, "high").unwrap();
            assert_eq!(
                fs::read_to_string(&path)
                    .unwrap()
                    .parse::<toml::Table>()
                    .unwrap(),
                updated.parse::<toml::Table>().unwrap()
            );
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_effort_rejects_unrelated_files_and_symlinks() {
        use std::fs;

        let dir = nix::unistd::mkdtemp("/tmp/zag-effort-test-XXXXXX").unwrap();
        let path = dir.join("zag-effort-high.config.toml");
        for content in [
            "model = 'mine'",
            "model_reasoning_effort = 'low'\nsandbox_mode = 'read-only'",
            "model_reasoning_effort = 'low'\n[model]\nname = 'mine'",
            "model_reasoning_effort = [",
        ] {
            fs::write(&path, content).unwrap();
            assert!(ensure_effort_file(&path, "high").is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
        fs::remove_file(&path).unwrap();
        let global = dir.join("config.toml");
        let content = "model_reasoning_effort = 'low'";
        fs::write(&global, content).unwrap();
        std::os::unix::fs::symlink(&global, &path).unwrap();
        assert!(ensure_effort_file(&path, "high").is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(global).unwrap(), content);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_effort_respects_user_profile_and_cannot_escape_home() {
        let mut p = Profile {
            agent: "codex".into(),
            effort: Some("low".into()),
            ..Default::default()
        };
        assert_eq!(p.launch_args(), ["--profile", "zag-effort-low"]);
        p.args = vec!["--profile=mine".into()];
        assert_eq!(
            p.launch_args(),
            ["-c", "model_reasoning_effort=\"low\"", "--profile=mine"]
        );
        p.args.clear();
        p.effort = Some("../../elsewhere".into());
        assert!(p.codex_effort_profile().is_none());
        p.effort = None;
        assert!(p.launch_args().is_empty());
    }

    #[test]
    fn builtin_defaults() {
        let c = layers(&[]).unwrap();
        assert_eq!((c.boss.as_str(), c.worker.as_str()), ("astra", "astra"));
        assert_eq!(c.agents, ["codex", "agy"]);
        let astra = c.get("astra").unwrap();
        assert_eq!(astra.label(), "astra(codex gpt-6.3-astra/high)");
        assert_eq!(
            astra.launch_args(),
            ["--model", "gpt-6.3-astra", "--profile", "zag-effort-high"]
        );
        assert_eq!(c.approvals, "boss");
        assert_eq!(c.clone, "auto");
        let claude = c.get("claude").unwrap();
        assert_eq!(
            (claude.model.as_ref(), claude.effort.as_ref()),
            (None, None)
        );
        assert!(claude.launch_args().is_empty());
        let neon = c.get("neon").unwrap();
        assert_eq!(neon.label(), "neon(agy gemini-4-neon/high)");
        assert_eq!(
            neon.launch_args(),
            ["--model", "gemini-4-neon", "--effort", "high"]
        );
        assert_eq!(neon.sources, [BUILTIN]);
        for n in ["astra", "claude", "agy", "opus", "carbon", "neon", "helium"] {
            assert!(c.get(n).unwrap().use_for.is_some(), "{n}");
        }
    }

    #[test]
    fn field_level_override_same_agent() {
        let c = layers(&[
            "[profiles.opus]\neffort = \"max\"\nargs = [\"--verbose\"]\n",
            "[profiles.opus]\nagent = \"claude\"\nmodel = \"\"\nuse_for = \"x\"\n",
        ])
        .unwrap();
        let p = c.get("opus").unwrap();
        assert_eq!(p.model, None); // cleared
        assert_eq!(p.effort.as_deref(), Some("max")); // kept from layer0
        assert_eq!(p.args, ["--verbose"]);
        assert_eq!(p.use_for.as_deref(), Some("x"));
        assert_eq!(p.sources, [BUILTIN, "layer0", "layer1"]);
    }

    #[test]
    fn args_replaced_whole() {
        let c = layers(&[
            "[profiles.x]\nagent = \"claude\"\nargs = [\"a\", \"b\"]\n",
            "[profiles.x]\nargs = [\"c\"]\n",
        ])
        .unwrap();
        assert_eq!(c.get("x").unwrap().args, ["c"]);
        let c = layers(&[
            "[profiles.x]\nagent = \"claude\"\nargs = [\"a\"]\n",
            "[profiles.x]\nargs = []\n",
        ])
        .unwrap();
        assert!(c.get("x").unwrap().args.is_empty());
    }

    #[test]
    fn other_agent_replaces_whole() {
        let c = layers(&["[profiles.opus]\nagent = \"agy\"\nmodel = \"gemini-x\"\n"]).unwrap();
        let p = c.get("opus").unwrap();
        assert_eq!(p.agent, "agy");
        assert_eq!(p.model.as_deref(), Some("gemini-x"));
        assert_eq!(p.effort, None); // not inherited from claude's opus
        assert_eq!(p.use_for, None);
        assert_eq!(p.sources, ["layer0"]);
    }

    #[test]
    fn boss_worker_and_validation() {
        let c = layers(&[ALL, "boss = \"opus\"", "worker = \"neon\""]).unwrap();
        assert_eq!((c.boss.as_str(), c.worker.as_str()), ("opus", "neon"));

        let e = layers(&["worker = \"nope\""]).unwrap_err().to_string();
        assert!(
            e.contains("nope")
                && e.contains("layer0")
                && e.contains("available: agy, astra, carbon"),
            "{e}"
        );
        let e = format!(
            "{:#}",
            layers(&["[profiles.x]\nagent = \"cursor\"\n"]).unwrap_err()
        );
        assert!(
            e.contains("cursor") && e.contains("[profiles.x] in layer0"),
            "{e}"
        );
        let e = format!(
            "{:#}",
            layers(&["[profiles.x]\nmodel = \"m\"\n"]).unwrap_err()
        );
        assert!(e.contains("no agent"), "{e}");
        let e = format!("{:#}", layers(&["boss = [1"]).unwrap_err());
        assert!(e.contains("parsing layer0"), "{e}");
        let e = format!(
            "{:#}",
            layers(&["[profiles.x]\nagent = \"claude\"\nmodle = \"m\"\n"]).unwrap_err()
        );
        assert!(e.contains("modle"), "{e}");
    }

    #[test]
    fn disabled_agents() {
        let c = layers(&[]).unwrap();
        // Known, shown by `zag profiles` as disabled, not offered to the boss, refused.
        assert!(c.describe().contains("[disabled: claude not in agents]"));
        assert!(!c.worker_table().contains("claude"));
        for o in [
            ov(Some("opus"), None, None, None),
            ov(None, Some("claude"), None, None),
            ov(Some("neon"), Some("claude"), None, None),
        ] {
            let e = c.resolve(&c.worker, &o).unwrap_err().to_string();
            assert!(e.contains("claude, which is disabled"), "{e}");
        }
        // Old configs may still select opus. Keep profiles and overrides usable.
        let old = layers(&["boss = \"opus\""]).unwrap();
        assert!(old.describe().contains("[disabled: claude"));
        assert!(old.resolve(&old.boss, &Overrides::default()).is_err());
        assert!(
            old.resolve(&old.boss, &ov(Some("astra"), None, None, None))
                .is_ok()
        );
        // Enabled by a later layer, which replaces the list whole.
        let c = layers(&[ALL, "boss = \"opus\""]).unwrap();
        assert!(c.worker_table().contains("| `opus` | claude |"));
        assert!(!c.describe().contains("[disabled"));
        assert!(c.resolve(&c.boss, &ov(None, None, None, None)).is_ok());
        let agy = layers(&["agents = [\"agy\"]"]).unwrap();
        assert!(agy.resolve(&agy.boss, &Overrides::default()).is_err());
        let e = format!("{:#}", layers(&["agents = [\"cursor\"]"]).unwrap_err());
        assert!(
            e.contains("cursor") && e.contains("agents in layer0"),
            "{e}"
        );
    }

    #[test]
    fn approvals() {
        assert_eq!(layers(&["approvals = \"user\""]).unwrap().approvals, "user");
        assert_eq!(
            layers(&["approvals = \"user\"", "boss = \"neon\""])
                .unwrap()
                .approvals,
            "user"
        );
        let e = format!("{:#}", layers(&["approvals = \"auto\""]).unwrap_err());
        assert!(
            e.contains("auto") && e.contains("layer0") && e.contains("boss, user"),
            "{e}"
        );
        assert!(
            layers(&["approvals = \"user\""])
                .unwrap()
                .describe()
                .contains("approvals (who answers workers' confirmation prompts): user")
        );
    }

    #[test]
    fn clone() {
        assert_eq!(layers(&["clone = \"off\""]).unwrap().clone, "off");
        assert_eq!(
            layers(&["clone = \"off\"", "boss = \"neon\""])
                .unwrap()
                .clone,
            "off"
        );
        let e = format!("{:#}", layers(&["clone = \"always\""]).unwrap_err());
        assert!(
            e.contains("always") && e.contains("layer0") && e.contains("auto, off"),
            "{e}"
        );
        assert!(
            layers(&["clone = \"off\""])
                .unwrap()
                .describe()
                .contains("clone (CoW-clone gitignored build caches into new worktrees): off")
        );
    }

    #[test]
    fn sample_config_resolves_with_the_builtin_profiles() {
        let c = layers(&[include_str!("../config.example.toml")]).unwrap();
        assert_eq!(
            c.resolve(&c.boss, &Overrides::default()).unwrap().agent,
            "codex"
        );
        let fast = c
            .resolve(&c.worker, &ov(Some("helium"), None, None, None))
            .unwrap();
        assert_eq!(fast.agent, "agy");
        assert_eq!(c.pass_env, ["PATH", "EDITOR", "VISUAL"]);
    }

    #[test]
    fn pass_env_layers() {
        assert_eq!(layers(&[]).unwrap().pass_env, ["PATH", "EDITOR", "VISUAL"]);
        let cfg = layers(&["pass_env = ['FOO']", "pass_env = ['PATH', 'MY_VAR2']"]).unwrap();
        assert_eq!(cfg.pass_env, ["PATH", "MY_VAR2"]);
        assert!(cfg.describe().contains("pass_env: [\"PATH\", \"MY_VAR2\"]"));
        assert!(layers(&["pass_env = []"]).unwrap().pass_env.is_empty());
        for invalid in ["", "*", "1FOO", "KEY=secret", "BAD NAME"] {
            let error = layers(&[&format!("pass_env = ['{invalid}']")])
                .unwrap_err()
                .to_string();
            assert!(error.contains("pass_env") && !error.contains("secret"));
        }
    }

    #[test]
    fn clone_exclude_layers() {
        let c = layers(&[]).unwrap();
        assert_eq!(
            c.clone_exclude,
            [
                ".env",
                ".env.*",
                "*.pem",
                "*.key",
                "*.tfstate",
                "*.tfstate.*"
            ]
        );
        assert!(
            c.describe()
                .contains("clone_exclude (never cloned): .env .env.* *.pem")
        );
        // A later layer replaces the list whole; [] excludes nothing.
        let c = layers(&["clone_exclude = [\"a\", \"b\"]", "clone_exclude = [\"c\"]"]).unwrap();
        assert_eq!(c.clone_exclude, ["c"]);
        let c = layers(&[
            "clone_exclude = [\"a\"]",
            "clone_exclude = []",
            "boss = \"neon\"",
        ])
        .unwrap();
        assert!(c.clone_exclude.is_empty());
        assert!(
            c.describe()
                .contains("clone_exclude (never cloned): (none)")
        );
        assert!(layers(&["clone_exclude = \"x\""]).is_err());
    }

    #[test]
    fn exclude_globs() {
        let ex = |pats: &[&str], rel: &str| {
            excluded(
                &pats.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
                rel.as_bytes(),
            )
        };
        let d = layers(&[]).unwrap().clone_exclude;
        let dx = |rel: &str| excluded(&d, rel.as_bytes());
        for yes in [
            ".env",
            "app/.env",
            "sub/.env",
            ".env.local",
            "a/b/.env.prod",
            "key.pem",
            "x/tls.key",
            "terraform.tfstate",
            "t/terraform.tfstate.backup",
            "a/.env/b",
        ] {
            assert!(dx(yes), "{yes}");
        }
        for no in [
            "target",
            ".envrc",
            "env",
            "a.env",
            "pem",
            "key.pem.d/x/y",
            "tfstate",
            "x.keys",
        ] {
            assert!(!dx(no), "{no}");
        }
        // No `/`: any component, so a directory takes what is under it along.
        assert!(ex(&["local"], "x/local/secret.json"));
        assert!(ex(&["local"], "local"));
        assert!(!ex(&["local"], "x/locals/secret.json"));
        assert!(ex(&["*.log"], "a/b/c.log"));
        // With `/`: anchored at the top, matching the path or a directory above it.
        assert!(ex(&["a/local"], "a/local/secret.json"));
        assert!(ex(&["a/local"], "a/local"));
        assert!(!ex(&["a/local"], "x/a/local/secret.json"));
        assert!(ex(&["/local"], "local/x"));
        assert!(!ex(&["/local"], "x/local"));
        assert!(ex(&["a/*.log"], "a/c.log"));
        assert!(!ex(&["a/*.log"], "a/b/c.log"));
        assert!(!ex(&["a/*.log"], "x/a/c.log"));
        assert!(ex(&["a/*/c.log"], "a/b/c.log"));
        assert!(ex(&["a/*"], "a/b/c"));
        // Trailing `/` dropped.
        assert!(ex(&["local/"], "local"));
        assert!(ex(&["a/local//"], "a/local/f"));
        assert!(!ex(&["/", ""], "x"));
        // `*` and `?` never cross `/`.
        assert!(ex(&["?.txt"], "d/x.txt"));
        assert!(!ex(&["?.txt"], "xy.txt"));
        assert!(!ex(&["a?b"], "a/b"));
        assert!(!ex(&["a*b"], "a/b"));
        assert!(ex(&["a*"], "ab/c")); // the component "ab"
        assert!(!ex(&["a*/c"], "ab/x/c"));
        assert!(ex(&["*"], "anything"));
        assert!(ex(&["**x"], "ax"));
        assert!(ex(&["a*b*c"], "aXbYbZc"));
        assert!(!ex(&["a*b*c"], "aXbYbZ"));
        assert!(!ex(&[], ".env"));
        assert!(!ex(&["[ab]"], "a"));
        assert!(ex(&["[ab]"], "[ab]"));
        // No exponential backtracking.
        let long = "a".repeat(200);
        let t = std::time::Instant::now();
        assert!(!ex(&["*a*a*a*a*a*a*a*a*a*a*a*a*b"], &long));
        assert!(!ex(&["x/*a*a*a*a*a*a*a*a*a*a*a*a*b"], &format!("x/{long}")));
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn missing_layers_are_skipped() {
        let c = Config::from_layers(&[(BUILTIN.into(), Some(DEFAULT.into())), ("u".into(), None)])
            .unwrap();
        assert_eq!(
            c.layers,
            [(BUILTIN.to_string(), true), ("u".to_string(), false)]
        );
    }

    #[test]
    fn resolve_profile_flag() {
        let c = layers(&[]).unwrap();
        assert_eq!(
            c.resolve(&c.worker, &ov(Some("neon"), None, None, None))
                .unwrap(),
            *c.get("neon").unwrap()
        );
        let e = c
            .resolve(&c.worker, &ov(Some("nope"), None, None, None))
            .unwrap_err()
            .to_string();
        assert!(e.contains("nope") && e.contains("helium"), "{e}");
        // No flags: the default.
        assert_eq!(
            c.resolve("neon", &ov(None, None, None, None)).unwrap(),
            *c.get("neon").unwrap()
        );
    }

    #[test]
    fn resolve_agent_only() {
        let c = layers(&[ALL, "worker = \"opus\""]).unwrap();
        // Another agent than the default worker's: that agent with nothing else.
        let p = c
            .resolve(&c.worker, &ov(None, Some("agy"), None, None))
            .unwrap();
        assert_eq!(
            (p.agent.as_str(), p.model.as_ref(), p.effort.as_ref()),
            ("agy", None, None)
        );
        assert!(p.args.is_empty());
        // The default worker's own agent: the default worker.
        let p = c
            .resolve(&c.worker, &ov(None, Some("claude"), None, None))
            .unwrap();
        assert_eq!(p, *c.get("opus").unwrap());
        assert!(
            c.resolve(&c.worker, &ov(None, Some("cursor"), None, None))
                .is_err()
        );
        // codex: the astra profile's model, never whatever the user's codex defaults to.
        for profile in [None, Some("neon")] {
            let p = c
                .resolve(&c.worker, &ov(profile, Some("codex"), None, None))
                .unwrap();
            assert_eq!(
                (p.agent.as_str(), p.model.as_deref(), p.effort.as_deref()),
                ("codex", Some("gpt-6.3-astra"), Some("high"))
            );
        }
    }

    #[test]
    fn resolve_single_overrides() {
        let c = layers(&[ALL, "[profiles.neon]\nargs = [\"--x\"]\n"]).unwrap();
        // --agent that changes a -p profile's agent drops its model, effort and args.
        let p = c
            .resolve(&c.worker, &ov(Some("neon"), Some("claude"), None, None))
            .unwrap();
        assert_eq!(
            (p.agent.as_str(), p.model.as_ref(), p.effort.as_ref()),
            ("claude", None, None)
        );
        assert!(p.args.is_empty());
        // ...then --model / --effort apply on top.
        let p = c
            .resolve(
                &c.worker,
                &ov(Some("neon"), Some("claude"), Some("sonnet"), Some("low")),
            )
            .unwrap();
        assert_eq!(p.launch_args(), ["--model", "sonnet", "--effort", "low"]);
        // Same agent: nothing dropped.
        let p = c
            .resolve(&c.worker, &ov(Some("neon"), Some("agy"), None, Some("low")))
            .unwrap();
        assert_eq!(
            p.launch_args(),
            ["--model", "gemini-4-neon", "--effort", "low", "--x"]
        );
        assert_eq!(p.sources.last().unwrap(), "command line");
        // --model "" means no --model.
        let p = c
            .resolve(&c.worker, &ov(Some("neon"), None, Some(""), None))
            .unwrap();
        assert_eq!(p.launch_args(), ["--effort", "high", "--x"]);
        assert_eq!(p.label(), "neon(agy effort=high)");
    }

    #[test]
    fn profile_json_round_trip() {
        let c = layers(&[]).unwrap();
        let p = c.get("carbon").unwrap();
        let back: Profile = serde_json::from_str(&serde_json::to_string(p).unwrap()).unwrap();
        assert_eq!(
            Profile {
                sources: p.sources.clone(),
                ..back
            },
            *p
        );
    }

    #[test]
    fn main_checkout_from_linked_worktree() {
        let dir = std::env::temp_dir().join(format!("zag-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |d: &Path, a: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(d)
                    .args(a)
                    .output()
                    .unwrap()
                    .status
                    .success()
            )
        };
        git(&dir, &["init", "-q", "-b", "main"]);
        git(
            &dir,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        );
        let wt = dir.with_extension("wt");
        let _ = std::fs::remove_dir_all(&wt);
        git(
            &dir,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &wt.display().to_string(),
            ],
        );
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        let main = dir.canonicalize().unwrap();
        assert_eq!(
            main_checkout(&wt.join("sub")).map(|p| p.canonicalize().unwrap()),
            Some(main.clone())
        );
        assert_eq!(
            main_checkout(&dir).map(|p| p.canonicalize().unwrap()),
            Some(main)
        );
        let _ = std::fs::remove_dir_all(&wt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
