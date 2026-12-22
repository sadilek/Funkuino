//! Reading a shell command line well enough to decide what it may do unasked.
//!
//! This is a gate, not a shell. Whatever it cannot follow counts as the case
//! that asks the user.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::files::file_name;
use crate::paths::{env_value, resolve};

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    /// A run of operator characters. `glued` means no space stood before it,
    /// which is what makes the 2 of `2>x` a file descriptor.
    Operator {
        text: String,
        glued: bool,
    },
}

const OPERATORS: &str = "();<>|&\n";

/// Split a command line like a shell would; None if a quote is left open.
fn tokens(command: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    // The word being read; Some("") for an empty quoted one.
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => out.extend(word.take().map(Token::Word)),
            '\'' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            '\n' => {}
                            c @ ('"' | '\\') => word.push(c),
                            // Kept with its backslash; a `\$` so still reads
                            // as a variable, which asks.
                            c => word.extend(['\\', c]),
                        },
                        c => word.push(c),
                    }
                }
            }
            '\\' => match chars.next()? {
                '\n' => {}
                c => word.get_or_insert_default().push(c),
            },
            c if OPERATORS.contains(c) => {
                let glued = word.is_some();
                out.extend(word.take().map(Token::Word));
                let mut text = String::from(c);
                while let Some(c) = chars.next_if(|c| OPERATORS.contains(*c)) {
                    text.push(c);
                }
                out.push(Token::Operator { text, glued });
            }
            c => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word.map(Token::Word));
    Some(out)
}

fn is_redirection(operator: &str) -> bool {
    operator.contains(['<', '>']) && !operator.contains([';', '|', '(', ')', '\n'])
}

/// What a command runs, as the key for "always allow": its first word. For our
/// own dispatcher the *subcommand* belongs to it, or an "always" for `funkuino
/// covers` would cover `funkuino sync` too.
pub fn head(command: &str) -> String {
    let mut words = tokens(command).unwrap_or_default().into_iter().map_while(|token| match token {
        Token::Word(word) => Some(word),
        Token::Operator { .. } => None,
    });
    let Some(first) = words.next() else { return command.trim().into() };
    match words.next() {
        Some(second) if file_name(Path::new(&first)) == "funkuino" => format!("funkuino {second}"),
        _ => first,
    }
}

/// Programs that run what follows them. An "always" for one would cover
/// anything at all.
const WRAPPERS: &[&str] = &[
    "sudo", "env", "command", "builtin", "exec", "eval", "nohup", "nice", "time", "xargs", "sh", "bash",
    "zsh", "dash", "fish",
];

/// The key "always allow" may remember for a command; None if its first words
/// do not say all it does.
pub fn lasting_head(command: &str) -> Option<String> {
    let head = head(command);
    let (program, sub) = head.split_once(' ').unwrap_or((&head, ""));
    let program = file_name(Path::new(program));
    // `FOO=1 funkuino sync`, and our own global options before the subcommand.
    let unclear = is_compound(command)
        || program.is_empty()
        || program.contains('=')
        || WRAPPERS.contains(&program.as_str())
        || sub.starts_with('-')
        || (may_sync(command) && sub != "sync" && program != "sync");
    (!unclear).then_some(head)
}

/// Might this command line sync to the box? `funkuino sync` in any spelling, and
/// a download that does so afterwards (`--sync`). Read as text, without the
/// quotes: that also sees into `sh -c "…"`, and a title that happens to
/// contain the word costs one question.
pub fn may_sync(command: &str) -> bool {
    static SYNC: OnceLock<Regex> = OnceLock::new();
    let sync = SYNC.get_or_init(|| {
        Regex::new(r"(?s)(?:\bfunkuino\b.*\b|\./(?:download\b.*--)?)sync(?:[^\w.-]|$)").unwrap()
    });
    sync.is_match(&command.replace(['\'', '"', '\\'], ""))
}

/// Does it run more than one command? "Always" keys on the first word, so it
/// must not be offered then: it would cover whatever trails behind.
pub fn is_compound(command: &str) -> bool {
    command.contains('`')
        || command.contains("$(")
        || tokens(command).is_none_or(|tokens| {
            tokens.iter().any(|token| matches!(token, Token::Operator { text, .. } if !is_redirection(text)))
        })
}

/// Where the agent may delete without asking. Resolved, because /tmp is a
/// symlink on macOS and targets are compared after resolving theirs.
fn temp_roots() -> Vec<PathBuf> {
    let mut roots =
        vec![resolve(Path::new("/tmp")), resolve(Path::new("/var/tmp")), resolve(&std::env::temp_dir())];
    roots.dedup();
    roots
}

/// `$TMPDIR` is the one variable worth resolving. If it is not set, the shell
/// would make `$TMPDIR/x` mean `/x`, so it then stays unresolved.
fn expand_tmpdir(text: &str) -> String {
    static VARIABLE: OnceLock<Regex> = OnceLock::new();
    let variable = VARIABLE.get_or_init(|| Regex::new(r"\$\{TMPDIR\}|\$TMPDIR\b").unwrap());
    match env_value("TMPDIR") {
        Some(dir) => variable.replace_all(text, regex::NoExpand(&dir)).into_owned(),
        None => text.into(),
    }
}

/// Holds something only the shell can resolve: a variable, a substitution, a
/// home folder, a brace expansion (`/tmp/{a,/../../etc}`).
fn is_dynamic(path: &str) -> bool {
    path.contains(['$', '`', '{']) || path.starts_with('~')
}

/// Is this path strictly below a temp folder?
fn is_temp(target: &str, cwd: Option<&Path>) -> bool {
    let target = expand_tmpdir(target);
    if is_dynamic(&target) {
        return false;
    }
    let path = match (Path::new(&target), cwd) {
        (path, _) if path.is_absolute() => path.to_path_buf(),
        (path, Some(cwd)) => cwd.join(path),
        (_, None) => return false,
    };
    // A wildcard folder may be a symlink to anywhere.
    let is_glob = |part: &Path| part.to_string_lossy().contains(['*', '?', '[']);
    // Written with a slash at the end, the last part is followed as well.
    let followed = usize::from(!target.ends_with('/'));
    if path.ancestors().skip(followed).filter_map(|p| p.file_name()).any(|name| is_glob(Path::new(name))) {
        return false;
    }
    let path = resolve(&path);
    temp_roots().iter().filter_map(|root| path.strip_prefix(root).ok()).any(|rest| {
        // `rm -rf /tmp/*` would take everybody else's temp files along.
        rest.components()
            .next()
            .is_some_and(|first| !first.as_os_str().to_string_lossy().chars().all(|c| "*?[]!.".contains(c)))
    })
}

/// Words that can take the shell to another folder without being a plain `cd`.
fn moves_shell(word: &str) -> bool {
    ["cd", "chdir", "pushd", "popd", "eval", "source", "."].contains(&word)
}

/// How often `rm` or `rmdir` occurs as a word. One the parser did not see as a
/// command of its own (`xargs rm`, `find -exec rm`, `sh -c "rm …"`) must ask.
fn count_rm_words(command: &str) -> usize {
    static WORD: OnceLock<Regex> = OnceLock::new();
    let word = WORD.get_or_init(|| Regex::new(r"(?:^|[^\w./-])(?:/usr)?(?:/bin/)?(?:rmdir|rm)").unwrap());
    let ends = |end: usize| !command[end..].starts_with(|c: char| c.is_alphanumeric() || "_.-".contains(c));
    word.find_iter(command).filter(|found| ends(found.end())).count()
}

/// Might this command line delete something outside the temp folders?
///
/// Fails closed: a command it cannot parse, a target it cannot resolve, an `rm`
/// it did not see as a command of its own all count as outside.
pub fn rm_outside_temp(command: &str, cwd: &Path) -> bool {
    let words = count_rm_words(command);
    let Some(tokens) = tokens(command) else { return words > 0 };

    // Simple commands, with the operators around them.
    let mut commands: Vec<(Vec<String>, String)> = vec![(Vec::new(), String::new())];
    let mut skip_word = false; // the file a redirection names
    for token in tokens {
        let last = commands.last_mut().expect("never empty");
        match token {
            Token::Word(_) if skip_word => skip_word = false,
            Token::Word(word) => last.0.push(word),
            Token::Operator { text, glued } if is_redirection(&text) => {
                if glued && last.0.last().is_some_and(|word| word.bytes().all(|b| b.is_ascii_digit())) {
                    last.0.pop(); // the 2 of 2>/dev/null
                }
                skip_word = true;
            }
            Token::Operator { text, .. } => {
                if text.contains(['<', '>']) {
                    return words > 0; // `)>file`, `<(…)`: not worth guessing
                }
                skip_word = false;
                last.1 = text;
                commands.push((Vec::new(), String::new()));
            }
        }
    }

    let mut cwd = Some(cwd.to_path_buf());
    // Did a cd that another command decides over (`false && cd /tmp`) set it?
    let mut conditional = false;
    let mut before = "";
    let mut checked = 0;
    for (argv, after) in &commands {
        let program = argv.first().map(|name| file_name(Path::new(name))).unwrap_or_default();
        if program == "cd" {
            // Followed only where the next command runs if and only if this cd
            // worked, in this very shell.
            let certain = argv.len() == 2 && after == "&&" && !before.contains('|');
            let target = expand_tmpdir(argv.get(1).map_or("", String::as_str));
            cwd = if !certain || is_dynamic(&target) || target.starts_with('-') {
                None
            } else if Path::new(&target).is_absolute() {
                Some(target.into())
            } else {
                cwd.map(|cwd| cwd.join(target))
            };
            conditional |= before == "&&";
        } else if argv.iter().any(|word| moves_shell(word)) || is_dynamic(&program) || program.contains('=') {
            cwd = None; // `{ cd …`, `command cd …`, `X=1 cd …`, `pushd …`
        } else if program == "rm" || program == "rmdir" {
            let mut only_paths = false;
            let mut targets = argv[1..].iter().filter(|arg| {
                let option = !only_paths && arg.starts_with('-');
                only_paths |= *arg == "--";
                !option
            });
            let first = targets.next();
            if first.is_none() || !first.into_iter().chain(targets).all(|path| is_temp(path, cwd.as_deref()))
            {
                return true;
            }
            checked += 1;
        }
        // A cd inside a subshell ends with it. And past anything but `&&` the
        // next command runs even if an earlier cd failed, which it will not if
        // the folder is there.
        if after.contains(')')
            || (after != "&&" && (conditional || !cwd.as_ref().is_some_and(|dir| dir.is_dir())))
        {
            cwd = None;
        }
        before = after;
    }
    checked < words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asks(command: &str) -> bool {
        rm_outside_temp(command, Path::new("/Users/kim/Music"))
    }

    #[test]
    fn deleting_temp_files_does_not_ask() {
        for command in [
            "ls -la",
            "echo farm; ls rm.txt",
            "rm -f /tmp/cover.webp",
            "rm -rf /tmp/work/*.jpg 2>/dev/null",
            "rm /tmp/a /var/tmp/b",
            "rmdir -- '/tmp/a b'",
            "ffmpeg -i a.webp /tmp/x.jpg && rm /tmp/x.jpg",
            "cd /tmp && rm -f cover.webp",
            "cd /tmp && ls; rm -f cover.webp",
            "(cd /tmp && rm x)",
            "/bin/rm /tmp/x >/dev/null 2>&1",
            "rm \\\n  /tmp/x",
        ] {
            assert!(!asks(command), "{command}");
        }
    }

    #[test]
    fn anything_else_asks() {
        for command in [
            "rm -rf files/Lieder",
            "rm /tmp/../etc/hosts",
            "rm -rf /tmp",
            "rm -rf /tmp/",
            "rm -rf /tmp/*",
            "rm -rf /tmp/.*",
            "rm",
            "rm ~/x",
            "rm $HOME/x",
            "rm /tmp/$(cat x)",
            "rm /tmp/`cat x`",
            "ls | xargs rm",
            "find . -name '*.mp3' -exec rm {} +",
            "sh -c 'rm -rf files'",
            "FOO=1 rm /tmp/x",
            "sudo rm /tmp/x",
            "rm 'unterminated",
            "cd /tmp; rm x",
            "cd /tmp\nrm x",
            "cd /tmp || rm x",
            "(cd /tmp && ls) && rm x",
            "rm /tmp/a files/b",
            "/usr/local/bin/rm files/b",
            "\\rm files/b",
        ] {
            assert!(asks(command), "{command}");
        }
    }

    #[test]
    fn tricks_that_only_look_like_temp_paths_ask() {
        for command in [
            // Line continuation, brace expansion, another variable's name.
            "rm /tmp/\\\n../etc/hosts",
            "rm /tmp/{a,/../../etc/hosts}",
            "rm -rf $TMPDIRECTORY/x",
            // The cd does not decide where rm runs.
            "true || cd /tmp && rm x",
            "ls | cd /tmp && rm x",
            "cd /tmp && cd - && rm x",
            "cd /tmp/does-not-exist-5e71 && ls; rm x",
            "false && cd /tmp && echo ready; rm x",
            "cd /tmp && { cd ~/Music; rm x; }",
            "cd /tmp && pushd ~/Music && rm x",
            "cd /tmp && command cd ~/Music && rm x",
            "cd /tmp && X=1 cd ~/Music && rm x",
            // The 2 is a file here, not a descriptor.
            "rm /tmp/a 2 > /dev/null",
            // A wildcard folder may be a symlink.
            "rm -rf /tmp/a*/files",
            "rm -rf /tmp/a*/",
        ] {
            assert!(asks(command), "{command}");
        }
    }

    #[test]
    fn the_head_keeps_our_subcommand() {
        assert_eq!(head("funkuino covers --force"), "funkuino covers");
        assert_eq!(head("/opt/x/bin/funkuino sync"), "funkuino sync");
        assert_eq!(head("'touch' x"), "touch");
        assert_eq!(head("./sync --dry-run"), "./sync");
    }

    #[test]
    fn always_is_offered_only_where_the_first_words_say_it_all() {
        assert_eq!(lasting_head("funkuino covers --force").as_deref(), Some("funkuino covers"));
        assert_eq!(lasting_head("funkuino sync --dry-run").as_deref(), Some("funkuino sync"));
        for command in [
            "funkuino --data-dir /x covers",
            "FOO=1 funkuino covers",
            "sudo ls",
            "sh -c 'ls'",
            "ls; rm x",
            "funkuino download x --sync",
            "",
        ] {
            assert_eq!(lasting_head(command), None, "{command}");
        }
    }

    #[test]
    fn a_sync_is_seen_in_any_spelling() {
        for command in [
            "funkuino sync",
            "cd files && /opt/bin/funkuino sync --dry-run",
            "funkuino --data-dir /x sync",
            "funkuino download 'https://x.invalid/?a=1&b=2' --sync",
            "funkuino download x \"--sy\"nc",
            "sh -c 'funkuino sync'",
            "./sync",
            "./download x --sync",
        ] {
            assert!(may_sync(command), "{command}");
        }
        for command in [
            "funkuino download x",
            "funkuino covers && cat status/sync-24_6F.json",
            "ls ./sync-old",
            "rsync -a ./x y",
        ] {
            assert!(!may_sync(command), "{command}");
        }
    }

    #[test]
    fn compound_commands_are_recognised() {
        for command in ["a; b", "a && b", "a | b", "a & b", "a\nb", "a $(b)", "a `b`", "a <(b)", "a 'x"] {
            assert!(is_compound(command), "{command}");
        }
        for command in ["touch x", "ls 2>&1", "a > /dev/null", "a &>x", "echo 'a; b'"] {
            assert!(!is_compound(command), "{command}");
        }
    }
}
