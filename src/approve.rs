//! Confirmation prompts in agent panes: show a pane's screen, approve a prompt once, or cancel it.
//!
//! zag only ever presses `1` (in codex, agy and claude: "yes, this once") or Esc (cancel). The other
//! options widen the agent's permissions for later, some of them in the user's global settings;
//! zag never picks them.

use crate::store::Store;
use crate::{plugin, zellij};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::time::Duration;

/// How long to wait after a key before looking at the screen again.
const SETTLE: Duration = Duration::from_millis(1500);
/// A prompt is the live one only if it sits at the bottom of the screen: at most this many
/// non-empty lines below its first option (the other options, wrapped, and the footer).
const MAX_TAIL: usize = 15;

/// The codex questions whose option 1 is known to be a plain one-time yes.
const CODEX_QUESTIONS: [&str; 2] = [
    "Would you like to run the following command?",
    "Would you like to make the following edits?",
];

/// Screen text without trailing blanks on each line, runs of blank lines squeezed to one, no
/// blank lines at either end, and full-width rules (lines of only `─`, `╌` or `━`) cut to a few
/// characters: they carry nothing but would fill the reader's context.
pub fn clean(screen: &str) -> String {
    let mut out: Vec<String> = vec![];
    for line in screen.lines().map(str::trim_end) {
        if line.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        let t = line.trim_start();
        let rule = t
            .chars()
            .next()
            .filter(|c| matches!(c, '─' | '╌' | '━'))
            .filter(|&c| t.chars().count() > 8 && t.chars().all(|x| x == c));
        out.push(match rule {
            Some(c) => format!(
                "{}{}",
                &line[..line.len() - t.len()],
                c.to_string().repeat(8)
            ),
            None => line.to_string(),
        });
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

/// A confirmation prompt found on a screen.
#[derive(Debug, PartialEq)]
pub struct Prompt {
    /// What it asks to confirm: the lines between its top border (or header) and the question; for
    /// codex, between the question and the options.
    pub body: String,
    /// The question line, e.g. "Do you want to proceed?".
    pub question: String,
}

impl Prompt {
    pub fn show(&self) -> String {
        format!("{}\n{}", self.body, self.question)
    }
}

/// `❯ 1. Yes` / `› 1. Yes, proceed (y)` / `> 1. Yes, run command` -> (1, "Yes, run command").
fn option(line: &str) -> Option<(u32, &str)> {
    let s = line.trim();
    let s = s
        .strip_prefix(['❯', '›'])
        .or_else(|| s.strip_prefix('>'))
        .unwrap_or(s)
        .trim_start();
    let (n, text) = s.split_once(". ")?;
    Some((n.parse().ok()?, text.trim()))
}

/// A line drawn all of `─`: the top border of a prompt box.
fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 10 && t.chars().all(|c| c == '─')
}

/// The live confirmation prompt on `screen` for an agent of kind `agent` (codex / agy / claude), or why
/// there is none that zag may answer.
pub fn find_prompt(screen: &str, agent: &str) -> Result<Prompt, String> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let yes = |l: &&str| match option(l) {
        Some((1, text)) => match agent {
            "claude" => text == "Yes",
            "codex" => text == "Yes, proceed (y)",
            _ => text == "Yes" || text.starts_with("Yes,") || text.starts_with("Yes "),
        },
        _ => false,
    };
    if !crate::config::AGENTS.contains(&agent) {
        return Err(format!(
            "zag does not know the confirmation prompts of {agent:?}"
        ));
    }
    let Some(o1) = lines.iter().rposition(yes) else {
        return Err(format!(
            "no {agent} confirmation prompt on the screen (no option \"1. Yes\")"
        ));
    };
    let tail: Vec<&str> = lines[o1 + 1..]
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if tail.len() > MAX_TAIL || !tail.iter().any(|l| l.contains("esc to cancel")) {
        return Err(format!(
            "no live {agent} confirmation prompt at the bottom of the screen"
        ));
    }
    if !tail.iter().any(|l| option(l).is_some_and(|(n, _)| n == 2)) {
        return Err(format!(
            "the {agent} prompt on the screen has no option 2; not a confirmation prompt zag knows"
        ));
    }
    if agent == "codex" {
        // Never match an older prompt above a new, unsupported first option.
        if tail
            .iter()
            .any(|line| option(line).is_some_and(|(n, _)| n == 1))
            || tail.last().map(|s| s.trim()) != Some("Press enter to confirm or esc to cancel")
            || tail
                .iter()
                .filter(|line| line.contains("esc to cancel"))
                .count()
                != 1
        {
            return Err("cannot identify the active Codex options".into());
        }
        return codex_prompt(&lines[..o1]);
    }
    let Some(q) = o1
        .checked_sub(1)
        .filter(|&q| lines[q].trim().ends_with('?'))
    else {
        return Err(format!(
            "the {agent} prompt on the screen has no question above its options"
        ));
    };
    let question = lines[q].trim();
    let option1 = option(lines[o1]).unwrap().1;
    // Where what it asks about starts.
    let start = match agent {
        "claude" => {
            if !(question.starts_with("Do you want to ")) {
                return Err(format!("unknown claude question {question:?}"));
            }
            lines[..q].iter().rposition(|l| is_rule(l))
        }
        _ if question == "Run this command?" && option1 == "Yes, run command" => lines[..q]
            .iter()
            .rposition(|l| l.trim() == "Requesting permission for:"),
        _ => {
            // Another agy prompt: take it only if option 1 is plainly a one-time yes.
            let lower = option1.to_lowercase();
            if [
                "always",
                "persist",
                "settings",
                "session",
                "conversation",
                "all ",
                "don't ask",
                "do not ask",
            ]
            .iter()
            .any(|w| lower.contains(w))
            {
                return Err(format!(
                    "option 1 of the agy prompt ({option1:?}) is not a plain one-time yes"
                ));
            }
            lines[..q].iter().rposition(|l| is_rule(l))
        }
    };
    let Some(start) = start else {
        return Err(format!(
            "cannot find where the {agent} prompt starts on the screen"
        ));
    };
    Ok(Prompt {
        body: clean(&lines[start + 1..q].join("\n")),
        question: question.to_string(),
    })
}

/// codex asks first, then shows what it asks about, then the options; `above` is the screen above
/// option 1. The question must be there exactly once: with a second one (a command that prints it,
/// say) zag could not tell where the prompt starts, and might show only the end of a command.
fn codex_prompt(above: &[&str]) -> Result<Prompt, String> {
    let mut asked = above
        .iter()
        .enumerate()
        .filter(|(_, l)| CODEX_QUESTIONS.contains(&l.trim()));
    let (Some((q, question)), None) = (asked.next(), asked.next()) else {
        return Err(
            "cannot tell where the codex prompt starts on the screen (no question zag knows, or several)"
                .into(),
        );
    };
    // The reason often repeats the command, and may be identical across prompts.
    // Only the action itself is suitable for matching an approval fragment.
    let marker = if question.trim() == CODEX_QUESTIONS[0] {
        "$ "
    } else {
        "Destination: "
    };
    let mut actions = above[q + 1..]
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim_start().starts_with(marker));
    let (Some((start, _)), None) = (actions.next(), actions.next()) else {
        return Err("cannot identify a unique Codex command or edit destination".into());
    };
    let action = &above[q + 1 + start..];
    // A live action is the last contiguous block before the numbered options.
    // A previous command in the transcript must not authorize a different dialog.
    let end = action
        .iter()
        .position(|l| l.trim().is_empty())
        .unwrap_or(action.len());
    if action[end..].iter().any(|l| !l.trim().is_empty())
        || action[1..end].iter().any(|l| {
            let line = l.trim();
            line.starts_with(['›', '•']) || line.ends_with('?') || option(line).is_some()
        })
    {
        return Err("ambiguous text between the Codex action and its options".into());
    }
    Ok(Prompt {
        body: clean(&action[..end].join("\n")),
        question: question.trim().to_string(),
    })
}

/// Text compared for the fragment check: line wraps, box gutters and all whitespace dropped.
fn squash(s: &str) -> String {
    s.lines()
        .map(|l| l.trim().trim_start_matches('│').trim())
        .collect::<String>()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// May zag answer the prompt on `screen` that the boss looked at? Only if there is a live one and
/// what it asks about contains `fragment` (whitespace and line wraps ignored).
pub fn check(screen: &str, agent: &str, fragment: &str) -> Result<Prompt, String> {
    let p = find_prompt(screen, agent)?;
    let want = squash(fragment);
    if want.chars().count() < 3 {
        return Err(format!(
            "fragment {fragment:?} is too short to tell one prompt from another"
        ));
    }
    if !squash(&p.body).contains(&want) {
        return Err(format!(
            "the prompt on the screen does not contain {fragment:?}; it now asks:\n{}",
            p.show()
        ));
    }
    Ok(p)
}

/// `zag screen`.
pub fn screen(store: &Store, session: &str, name: &str, full: bool) -> Result<()> {
    let (key, _) = store.by_alias(name)?;
    if zellij::find_pane(session, &key)?.is_none() {
        bail!("{name}'s pane ({key}) is gone");
    }
    println!("{}", clean(&zellij::dump_screen(session, &key, full)?));
    Ok(())
}

/// The plugin's live status of agent `name`, and its pane.
fn status(session: &str, name: &str) -> Result<(String, String)> {
    let out = match plugin::call(session, "status", name) {
        Ok(s) => s,
        // A plugin instance from an older zag (it lives as long as the session): read `ls`.
        Err(e) if e.to_string().contains("unknown command") => plugin::call(session, "ls", "{}")?
            .lines()
            .find_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.len() > 3 && f[0] == name).then(|| format!("{} {}", f[2], f[3]))
            })
            .with_context(|| format!("the zag plugin does not know an agent named {name:?}"))?,
        Err(e) => return Err(e),
    };
    if out.is_empty() {
        bail!(
            "the zag plugin gave no answer (not granted its permissions? run `zag` in a zellij tab)"
        );
    }
    let (pane, state) = out
        .split_once(' ')
        .with_context(|| format!("unexpected status answer {out:?}"))?;
    Ok((pane.to_string(), state.trim().to_string()))
}

/// Checks (a) and (b) for approve / deny; returns the pane and the screen's prompt.
fn blocked_prompt(
    store: &Store,
    session: &str,
    me: &str,
    name: &str,
    fragment: Option<&str>,
) -> Result<(String, String, Prompt)> {
    let (key, rec) = store.by_alias(name)?;
    if rec.role.as_deref() != Some("worker") {
        bail!("{name:?} is not a worker; zag only answers workers' prompts");
    }
    if rec.boss.as_deref() != Some(me) {
        bail!("only {name}'s boss may answer its prompts");
    }
    let agent = rec.kind.clone().unwrap_or_default();
    plugin::sync(session, store)?;
    let (pane, state) = status(session, name)?;
    if pane != key {
        bail!("the zag plugin has {name} in {pane}, zag's records in {key}; not touching either");
    }
    if state != "blocked" {
        bail!("nothing typed: {name} is {state}, not blocked on a confirmation prompt");
    }
    let screen = zellij::dump_screen(session, &key, false)?;
    let prompt = match fragment {
        Some(f) => check(&screen, &agent, f),
        None => find_prompt(&screen, &agent),
    };
    let prompt = prompt.map_err(|e| anyhow::anyhow!("nothing typed: {e}"))?;
    Ok((key, agent, prompt))
}

/// After a key: is a prompt (the same or a new one) still up?
fn after(session: &str, key: &str, agent: &str, name: &str) -> Result<()> {
    std::thread::sleep(SETTLE);
    if let Ok(p) = find_prompt(&zellij::dump_screen(session, key, false)?, agent) {
        println!(
            "{name} still shows a confirmation prompt (the same one, or the next):\n{}",
            p.show()
        );
    }
    Ok(())
}

/// `zag approve`: press "yes, this once".
pub fn approve(store: &Store, session: &str, me: &str, name: &str, fragment: &str) -> Result<()> {
    let (key, agent, prompt) = blocked_prompt(store, session, me, name, Some(fragment))?;
    zellij::write_chars(session, &key, "1")?;
    println!("approved once: {}\n{}", prompt.question, prompt.body);
    after(session, &key, &agent, name)
}

/// `zag deny`: cancel the prompt (Esc), then queue `message` for the worker, if any.
pub fn deny(
    store: &Store,
    session: &str,
    me: &str,
    name: &str,
    message: Option<&str>,
) -> Result<()> {
    let (key, agent, prompt) = blocked_prompt(store, session, me, name, None)?;
    zellij::write_bytes(session, &key, &[0x1b])?;
    println!("denied: {}\n{}", prompt.question, prompt.body);
    if let Some(m) = message.filter(|m| !m.trim().is_empty()) {
        println!(
            "{}",
            plugin::call(
                session,
                "send",
                &json!({ "from": me, "to": name, "body": m }).to_string()
            )?
        );
    }
    after(session, &key, &agent, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE_BASH: &str = include_str!("testdata/claude-bash.txt");
    const CLAUDE_WRITE: &str = include_str!("testdata/claude-write.txt");
    const CLAUDE_LONG: &str = include_str!("testdata/claude-long.txt");
    const CODEX_RUN: &str = include_str!("testdata/codex-run.txt");
    const CODEX_EDIT: &str = include_str!("testdata/codex-edit.txt");
    const CODEX_LONG: &str = include_str!("testdata/codex-long.txt");
    const AGY_RUN: &str = include_str!("testdata/agy-run.txt");
    /// A worker started by `zag _run` (`claude -n w1`: its name sits in the bottom border).
    const CLAUDE_WORKER: &str = include_str!("testdata/claude-worker.txt");

    #[test]
    fn clean_squeezes() {
        assert_eq!(clean("\n\n a  \n\n\n b\t\n\n"), " a\n\n b");
        assert_eq!(
            clean(&format!(
                " {}\n x {}\n{}",
                "╌".repeat(200),
                "─".repeat(30),
                "─".repeat(5)
            )),
            format!(
                " {}\n x {}\n{}",
                "╌".repeat(8),
                "─".repeat(30),
                "─".repeat(5)
            )
        );
    }

    #[test]
    fn claude_bash() {
        let p = find_prompt(CLAUDE_BASH, "claude").unwrap();
        assert_eq!(p.question, "Do you want to proceed?");
        assert!(
            p.body.starts_with(" Bash command") && p.body.contains(" touch x"),
            "{}",
            p.body
        );
        assert!(check(CLAUDE_BASH, "claude", "touch x").is_ok());
        assert!(check(CLAUDE_BASH, "claude", "touchx").is_ok()); // whitespace is ignored
        let e = check(CLAUDE_BASH, "claude", "touch y").unwrap_err();
        assert!(
            e.contains("does not contain") && e.contains("touch x"),
            "{e}"
        );
        // The options and the transcript above the box are not the prompt.
        assert!(check(CLAUDE_BASH, "claude", "always allow").is_err());
        assert!(check(CLAUDE_BASH, "claude", "Creating empty file").is_err());
        assert!(
            check(CLAUDE_BASH, "claude", "x")
                .unwrap_err()
                .contains("too short")
        );
        // An agent zag knows no prompts of.
        assert!(find_prompt(CLAUDE_BASH, "other").is_err());
        assert!(find_prompt(CLAUDE_BASH, "codex").is_err());
    }

    #[test]
    fn claude_write_and_wrapped_command() {
        let p = check(CLAUDE_WRITE, "claude", "notes.txt").unwrap();
        assert_eq!(p.question, "Do you want to create notes.txt?");
        // A command wrapped over two lines, behind a `│` gutter.
        assert!(check(CLAUDE_LONG, "claude", "dddddddddd-eeeeeeeeee").is_ok());
        assert!(
            check(
                CLAUDE_LONG,
                "claude",
                "echo aaaaaaaaaa-bbbbbbbbbb-cccccccccc-dddddddddd-eeeeeeeeee-ffffffffff > long.txt"
            )
            .is_ok()
        );
        assert!(check(CLAUDE_LONG, "claude", "> short.txt").is_err());
        assert_eq!(
            check(CLAUDE_WORKER, "claude", "ls -l x").unwrap().question,
            "Do you want to proceed?"
        );
    }

    #[test]
    fn codex() {
        let p = check(CODEX_RUN, "codex", "$ touch zz-probe.txt").unwrap();
        assert_eq!(p.question, "Would you like to run the following command?");
        assert!(!p.body.contains("Reason: "), "{}", p.body);
        let changed = CODEX_RUN.replace("$ touch zz-probe.txt", "$ echo other");
        assert!(check(&changed, "codex", "touch zz-probe.txt").is_err());
        assert!(check(CODEX_EDIT, "codex", "Apply proposed file edits").is_err());
        assert!(find_prompt(&CODEX_RUN.replace("$ touch", "touch"), "codex").is_err());
        let stale = CODEX_RUN.replace("› 1.", "  Allow a different operation?\n\n› 1.");
        assert!(check(&stale, "codex", "touch zz-probe.txt").is_err());
        let newer = CODEX_EDIT[CODEX_EDIT.find(CODEX_QUESTIONS[1]).unwrap()..]
            .replace("Yes, proceed (y)", "Yes, and always (y)");
        assert!(
            check(
                &format!("{CODEX_RUN}\n{newer}"),
                "codex",
                "touch zz-probe.txt"
            )
            .is_err()
        );
        // The transcript above and the options are not the prompt.
        assert!(check(CODEX_RUN, "codex", "Nothing else").is_err());
        assert!(check(CODEX_RUN, "codex", "don't ask again").is_err());
        let p = check(CODEX_EDIT, "codex", "repo.wt/w1/notes.txt").unwrap();
        assert_eq!(p.question, "Would you like to make the following edits?");
        // Wrapped mid-word.
        assert!(check(CODEX_LONG, "codex", "mmmmmmmmmm-nnnnnnnnnn > long.txt").is_ok());
        assert!(find_prompt(CODEX_RUN, "claude").is_err());
        // Another first option, another question, or the question twice: not zag's to answer.
        for (from, to) in [
            ("1. Yes, proceed (y)", "1. Yes, and always (y)"),
            (
                "Would you like to run the following command?",
                "Would you like fries?",
            ),
            (
                "  $ touch",
                "  Would you like to run the following command?\n  $ touch",
            ),
        ] {
            assert!(CODEX_RUN.contains(from));
            assert!(
                find_prompt(&CODEX_RUN.replace(from, to), "codex").is_err(),
                "{to}"
            );
        }
        // Answered: gone from the bottom of the screen.
        let stale = format!("{CODEX_RUN}\n{}", "output\n".repeat(20));
        assert!(find_prompt(&stale, "codex").is_err());
        // The folder trust dialog is the user's.
        let trust = "  Trust this folder? Continue only if you trust these files.\n\n› 1. Trust and continue\n  2. Back to Agent Command Center\n\n  enter continue · esc back · ^c quit\n";
        assert!(find_prompt(trust, "codex").is_err());
    }

    #[test]
    fn agy_run() {
        let p = check(AGY_RUN, "agy", "touch x").unwrap();
        assert_eq!(p.question, "Run this command?");
        assert_eq!(p.body, "   touch x");
        assert!(find_prompt(AGY_RUN, "claude").is_err());
        // "● Ran (touch x)" above is history, "touch" in option 2 is an option.
        assert!(check(AGY_RUN, "agy", "Ran").is_err());
        assert!(check(AGY_RUN, "agy", "start with").is_err());
    }

    #[test]
    fn no_prompt_or_stale_prompt() {
        let idle =
            "❯ 运行 touch x\n  Did not run 1 call\n  ⎿  $ touch x\n──────────\n❯\n──────────\n";
        assert!(
            find_prompt(idle, "claude")
                .unwrap_err()
                .contains("no claude confirmation prompt")
        );
        // The prompt scrolled up with lots of output below it: not the live one.
        let stale = format!("{CLAUDE_BASH}\n{}", "output\n".repeat(20));
        assert!(
            find_prompt(&stale, "claude")
                .unwrap_err()
                .contains("bottom")
        );
        // A box whose question is not one claude asks for permission.
        let other = CLAUDE_BASH.replace("Do you want to proceed?", "Shall we?");
        assert!(find_prompt(&other, "claude").is_err());
    }

    #[test]
    fn agy_other_prompts() {
        let generic = |opt1: &str| {
            format!(
                "> do it\n\nEdit\n──────────────────────\n\nRequesting edit of:\n   /x/y.rs\n\nAllow this edit?\n> 1. {opt1}\n  2. No, cancel\n\n  esc to cancel\n"
            )
        };
        let p = check(&generic("Yes, allow edit"), "agy", "/x/y.rs").unwrap();
        assert_eq!(p.question, "Allow this edit?");
        assert!(find_prompt(&generic("Yes"), "agy").is_ok());
        for bad in [
            "Yes, and always allow",
            "Yes, allow for this session",
            "Yes, allow all edits",
            "Allow",
        ] {
            assert!(find_prompt(&generic(bad), "agy").is_err(), "{bad}");
        }
        // The usual command prompt, but option 1 changed: no.
        assert!(
            find_prompt(
                &AGY_RUN.replace("1. Yes, run command", "1. Yes, always run"),
                "agy"
            )
            .is_err()
        );
    }
}
