//! What the agent may do, and what it is told.
//!
//! Permissions are "auto" plus guardrails. Claude Code evaluates its rules in
//! the order deny, ask, mode, allow: the ask rules always raise a card in the
//! browser, the allowlist saves the harmless calls a round trip, and everything
//! else is decided by the auto-mode classifier, which approves or denies but
//! never asks.

use std::fs;

use serde_json::{json, Value};

use super::shell;
use crate::files;
use crate::paths;

/// `funkuino <command>` is the spelling the agent is told to use. The `./`
/// wrappers are listed too, since a checkout has them.
const ALLOW: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "TodoWrite",
    "Bash(funkuino download*)",
    "Bash(funkuino prepare*)",
    "Bash(funkuino covers*)",
    "Bash(./download*)",
    "Bash(./prepare*)",
    "Bash(./covers*)",
    "Bash(yt-dlp*)",
    "Bash(ffmpeg*)",
    "Bash(ffprobe*)",
    "Bash(ls*)",
    "Bash(mkdir*)",
    "Bash(mv*)",
    "Bash(cat*)",
    "Bash(head*)",
    "Bash(tail*)",
    "Bash(grep*)",
    "Bash(find*)",
    "Bash(wc*)",
    "Bash(stat*)",
    "Bash(file*)",
    "Bash(du*)",
    "Bash(echo*)",
    "Bash(sleep*)",
];

/// A spelling missing here does not fail loudly: the call silently goes to the
/// classifier. rm is not here but in `gate`, because a text pattern cannot
/// tell cleaning up a temp file from deleting the library.
const ASK: &[&str] = &[
    // The question cards only work because this tool asks.
    "AskUserQuestion",
    // Uploads. `funkuino download --sync` does too; `gate` sees to that.
    "Bash(funkuino sync*)",
    "Bash(./sync*)",
    // Marks covers as printed, or places an order.
    "Bash(funkuino cards*)",
    "Bash(./cards*)",
    // Either of the above behind a global option.
    "Bash(funkuino --*)",
    "Bash(sudo*)",
    "Bash(git push*)",
];

fn strings(value: &Value) -> impl Iterator<Item = String> + '_ {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string)
}

fn read_json(path: &std::path::Path) -> Value {
    // A broken file must not take the agent down.
    fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// The (allow, ask) patterns: ours, those an installed extension declares for
/// itself in `<name>.permissions.json`, and this machine's `.agent-allow.json`.
pub fn rules() -> (Vec<String>, Vec<String>) {
    let mut allow: Vec<String> = ALLOW.iter().map(|rule| rule.to_string()).collect();
    let mut ask: Vec<String> = ASK.iter().map(|rule| rule.to_string()).collect();
    allow.extend(strings(&read_json(&paths::data_or_checkout(".agent-allow.json"))));
    for file in files::with_extension(&paths::extensions_dir(), "json") {
        if files::file_name(&file).ends_with(".permissions.json") {
            let declared = read_json(&file);
            allow.extend(strings(&declared["allow"]));
            ask.extend(strings(&declared["ask"]));
        }
    }
    (allow, ask)
}

/// Is this the agent syncing? While Studio itself uses the box that would only
/// fail.
pub fn is_sync(tool: &str, input: &Value) -> bool {
    tool == "Bash" && shell::may_sync(command_of(input))
}

fn command_of(input: &Value) -> &str {
    input["command"].as_str().unwrap_or_default()
}

/// What "always allow" would remember for a call; None when it must not be
/// offered.
pub fn always_pattern(tool: &str, input: &Value) -> Option<String> {
    if tool != "Bash" {
        return Some(tool.into());
    }
    shell::lasting_head(command_of(input)).map(|head| format!("Bash({head})"))
}

/// Answer the PreToolUse hook: an rm that reaches beyond the temp folders asks,
/// and so does a sync, which text patterns alone would miss behind the allowed
/// `funkuino download`. It only ever escalates. An answer of "allow" would
/// approve the rest of a compound command too, so a harmless command gets no
/// answer and goes on to the other rules.
pub fn gate(hook: &Value) -> Value {
    let command = command_of(&hook["tool_input"]);
    let cwd = hook["cwd"].as_str().filter(|dir| !dir.is_empty());
    let cwd = cwd.map_or_else(|| paths::data_root().to_path_buf(), Into::into);
    let reason = if shell::rm_outside_temp(command, &cwd) {
        "Löscht Dateien außerhalb des Temp-Ordners"
    } else if shell::may_sync(command) {
        "Überträgt Dateien auf den ESPuino"
    } else {
        return json!({});
    };
    json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "ask",
        "permissionDecisionReason": reason,
    }})
}

const SYSTEM: &str = "\
You are running inside Funkuino Studio. The project's commands are on your PATH as `funkuino <command>` \
(download, prepare, covers, sync, cards, plus any locally installed ones) — always use that form, never the ./ \
wrappers or an absolute path, because your working directory is the DATA folder and need not contain them. They are \
one compiled program: there is no source code to read, and CLAUDE.md describes what they do. For anything they do \
not cover use shell tools, ffmpeg and yt-dlp. Never run a bare `funkuino sync` (a real upload to the device) unless \
the user explicitly asks for it. rm, sudo, git push, `funkuino sync` and `funkuino cards` always interrupt the user \
for approval — avoid them unless genuinely needed. So does rm/rmdir, except of files in the temp folder (/tmp or \
$TMPDIR, given as an absolute path or after `cd` into it with &&): put scratch files there, and you may delete them \
freely.";

/// Appended to Claude Code's own system prompt: the rules above, the project's
/// CLAUDE.md, and this machine's additions.
pub fn system_prompt() -> String {
    let mut parts = vec![SYSTEM.to_string()];
    // Running in the checkout, the CLI finds CLAUDE.md by itself.
    if paths::checkout() != Some(paths::data_root()) {
        parts.push(paths::KNOWLEDGE.into());
    }
    parts.extend(fs::read_to_string(paths::data_or_checkout("CLAUDE.local.md")));
    parts.join("\n\n")
}

/// The first message for a pasted URL.
pub fn intake_prompt(url: &str) -> String {
    format!(
        "\
The user pasted this URL into Funkuino Studio: {url}
Handle the complete intake: probe it with `funkuino download --probe <url>` (one call: playlist title, every entry \
with its duration, the first track's tags and the default names, as JSON; Premium-only tracks need no cookies for \
it), classify -- single song / music album / Hoerspiel (audiobook) / multi-story Folge -- then download with the \
correct wrapper invocation and flags per the project instructions (CLAUDE.md and any local additions).
Before downloading, look in files/ for the series or artist this belongs to and reuse its exact spelling, continuing \
its numbering (see \"Matching the existing library\" in CLAUDE.md) -- but a _ in a folder name stands for a \
character file names cannot hold (e.g. ???): pass the real name, the folder comes out the same. Ask when the match \
or the number is unclear instead of creating a second folder.
The download prints its target folder (new, or existing with how many files and Folgen) and where the card cover \
went (\"cover -> ...\") or a WARNING saying why there is none; take that as the folder and cover check. Verify \
results: naming conventions, tags; do any needed renames/regrouping (multi-story Folgen per the documented \
convention).
When a judgment call is needed (classification unclear, naming/attribution choices, Folge number, intro wording), \
ask the user with the AskUserQuestion tool -- questions and options in GERMAN.
Do NOT run a real `funkuino sync` or `funkuino cards` print unless the user approves; you may suggest it at the end. \
Report a concise German summary of what landed where.
Communicate with the user in German."
    )
}

pub fn chat_prompt(text: &str) -> String {
    format!(
        "[Running inside Funkuino Studio (data folder at {}). Answer in German.]\n\n{text}",
        paths::data_root().display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_and_syncing_ask_and_the_rest_goes_on() {
        let asks = |command: &str| {
            let hook = json!({"cwd": "/Users/kim/Music", "tool_input": {"command": command}});
            gate(&hook)["hookSpecificOutput"]["permissionDecision"] == "ask"
        };
        for command in ["funkuino download https://x.invalid --sync", "rm -rf files", "funkuino sync"] {
            assert!(asks(command), "{command}");
        }
        for command in ["funkuino download https://x.invalid", "rm /tmp/x", "ls"] {
            assert!(!asks(command), "{command}");
        }
        let input = json!({"command": "funkuino download https://x.invalid --sync"});
        assert_eq!(always_pattern("Bash", &input), None);
    }
}
