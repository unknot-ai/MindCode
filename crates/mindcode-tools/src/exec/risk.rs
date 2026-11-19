//! Static risk assessment of shell command lines.

use mindcode_core::Risk;

const PUNCTUATION: &str = ";&|()<>";
const SHELL_META: &str = "|&;()<>`$*?[]{}~\r\n";
const READ_ONLY: [&str; 9] = [
    "cat", "head", "grep", "ls", "printenv", "pwd", "tail", "wc", "which",
];
const DANGEROUS: [&str; 9] = [
    "chmod", "chown", "dd", "kill", "mkfs", "mount", "rm", "shutdown", "sudo",
];
const SHELLS: [&str; 5] = ["sh", "bash", "dash", "zsh", "ksh"];
const ENV_OPTIONS_WITH_VALUE: [&str; 6] =
    ["-u", "--unset", "-C", "--chdir", "-S", "--split-string"];

/// Splits a command line into words the way a POSIX shell would, without
/// expanding anything. With `operators`, runs of `;&|()<>` are words of their
/// own. `None` when a quote is left open.
fn tokenize(text: &str, operators: bool) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_operator = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let is_operator = operators && PUNCTUATION.contains(c);
        if in_token && (in_operator != is_operator || c.is_whitespace()) {
            tokens.push(std::mem::take(&mut current));
            in_token = false;
        }
        if c.is_whitespace() {
            continue;
        }
        in_token = true;
        in_operator = is_operator;
        match c {
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    inner => current.push(inner),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => match chars.next()? {
                        escaped @ ('"' | '\\' | '$' | '`') => current.push(escaped),
                        other => {
                            current.push('\\');
                            current.push(other);
                        }
                    },
                    inner => current.push(inner),
                }
            },
            '\\' => current.push(chars.next()?),
            other => current.push(other),
        }
    }
    if in_token {
        tokens.push(current);
    }
    Some(tokens)
}

/// The leftmost command substitution that contains no further one:
/// `(start, end, inner start, inner end)` as byte offsets.
fn innermost_substitution(text: &str) -> Option<(usize, usize, usize, usize)> {
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if bytes[start] == b'`' {
            let length = bytes[start + 1..].iter().position(|b| *b == b'`')?;
            return Some((start, start + length + 2, start + 1, start + 1 + length));
        }
        if bytes[start] == b'$' && bytes.get(start + 1) == Some(&b'(') {
            let inner = start + 2;
            let stop = bytes[inner..].iter().position(|b| matches!(b, b'(' | b')'));
            if let Some(offset) = stop.filter(|offset| bytes[inner + offset] == b')') {
                return Some((start, inner + offset + 1, inner, inner + offset));
            }
        }
    }
    None
}

fn is_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((name, _)) if !token.starts_with(['/', '.']) => {
            !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

fn base_name(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

/// Whether any command position holds a destructive command, looking through
/// command substitutions and the wrappers `sh -c`, `env` and `command`.
fn contains_dangerous(command: &str) -> bool {
    let mut text = command.to_string();
    while let Some((start, end, inner_start, inner_end)) = innermost_substitution(&text) {
        if contains_dangerous(&text[inner_start..inner_end]) {
            return true;
        }
        text.replace_range(start..end, " ");
    }
    let Some(tokens) = tokenize(&text, true) else {
        return false;
    };
    // Redirections are operators too but are not followed by a command.
    let is_boundary = |token: &str| !token.is_empty() && token.chars().all(|c| ";&|()".contains(c));
    let mut index = 0;
    let mut expecting_command = true;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        if is_boundary(token) {
            expecting_command = true;
            index += 1;
            continue;
        }
        if !expecting_command || is_assignment(token) {
            index += 1;
            continue;
        }
        let base = base_name(token);
        if DANGEROUS.contains(&base) {
            return true;
        }
        if SHELLS.contains(&base) {
            index += 1;
            while index < tokens.len() && !is_boundary(&tokens[index]) {
                let option = tokens[index].as_str();
                let runs_string =
                    option.starts_with('-') && !option.starts_with("--") && option.contains('c');
                index += 1;
                if runs_string {
                    if let Some(script) = tokens.get(index).filter(|t| !is_boundary(t)) {
                        if contains_dangerous(script) {
                            return true;
                        }
                        index += 1;
                    }
                    break;
                }
            }
            expecting_command = false;
            continue;
        }
        if base == "env" {
            index += 1;
            while let Some(wrapped) = tokens.get(index) {
                if wrapped == "--" {
                    index += 1;
                    break;
                }
                if ENV_OPTIONS_WITH_VALUE.contains(&wrapped.as_str()) {
                    index += 2;
                } else if wrapped.starts_with('-') || is_assignment(wrapped) {
                    index += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        if base == "command" {
            index += 1;
            while tokens.get(index).is_some_and(|t| t.starts_with('-')) {
                index += 1;
            }
            continue;
        }
        expecting_command = false;
        index += 1;
    }
    false
}

fn is_read_only_git(arguments: &[String]) -> bool {
    let Some((subcommand, options)) = arguments.split_first() else {
        return false;
    };
    let allowed: &[&str] = match subcommand.as_str() {
        "branch" => {
            return options.iter().all(|option| {
                [
                    "--list",
                    "--all",
                    "-a",
                    "--remotes",
                    "-r",
                    "--show-current",
                    "-v",
                    "-vv",
                    "--no-color",
                    "--no-column",
                ]
                .contains(&option.as_str())
            })
        }
        "status" => &[
            "-s",
            "--short",
            "-b",
            "--branch",
            "--porcelain",
            "--porcelain=v1",
            "--porcelain=v2",
            "-z",
            "--null",
            "--untracked-files",
            "--untracked-files=no",
            "--untracked-files=normal",
            "--untracked-files=all",
            "--ignored",
            "--no-renames",
            "--no-column",
        ],
        "rev-parse" => &[
            "--verify",
            "--quiet",
            "-q",
            "--short",
            "--show-toplevel",
            "--git-dir",
            "--is-inside-work-tree",
            "--show-prefix",
            "--abbrev-ref",
            "--symbolic-full-name",
            "--is-bare-repository",
        ],
        // diff, log and show may run textconv filters or external diff drivers.
        _ => return false,
    };
    for option in options {
        if option == "--" {
            return true;
        }
        if option.starts_with('-') && !allowed.contains(&option.as_str()) {
            return false;
        }
    }
    true
}

fn is_read_only_rg(arguments: &[String]) -> bool {
    const FLAGS: &[&str] = &[
        "--files",
        "--hidden",
        "--no-ignore",
        "--no-ignore-vcs",
        "--line-number",
        "--no-line-number",
        "--files-with-matches",
        "--files-without-match",
        "--ignore-case",
        "--smart-case",
        "--case-sensitive",
        "--fixed-strings",
        "--word-regexp",
        "--line-regexp",
        "--count",
        "--count-matches",
        "--only-matching",
        "--quiet",
        "--json",
        "--no-heading",
        "--heading",
        "--stats",
        "--multiline",
        "--multiline-dotall",
        "--pcre2",
        "--text",
        "--no-messages",
        "--no-config",
        "--follow",
        "--null",
        "--null-data",
    ];
    const VALUED: &[&str] = &[
        "-e",
        "--regexp",
        "-f",
        "--file",
        "-g",
        "--glob",
        "--iglob",
        "-t",
        "--type",
        "-T",
        "--type-not",
        "-m",
        "--max-count",
        "-A",
        "--after-context",
        "-B",
        "--before-context",
        "-C",
        "--context",
        "--max-depth",
        "--max-filesize",
        "--color",
        "--colors",
        "--sort",
        "--sortr",
        "--encoding",
        "--threads",
        "-j",
    ];
    let mut index = 0;
    while index < arguments.len() {
        let option = arguments[index].as_str();
        if option == "--" {
            return true;
        }
        if VALUED.contains(&option) {
            index += 2;
            if index > arguments.len() {
                return false;
            }
            continue;
        }
        if option.starts_with("--") {
            let valued = option
                .split_once('=')
                .is_some_and(|(name, _)| VALUED.contains(&name));
            if !FLAGS.contains(&option) && !valued {
                return false;
            }
        } else if option.len() > 1
            && option.starts_with('-')
            && !option[1..]
                .chars()
                .all(|c| "nNliIsSFwxcoqUPauL0vHh".contains(c))
        {
            return false;
        }
        index += 1;
    }
    true
}

/// The words of a command that needs no shell features and names its
/// program without a path, if it is one of the known read-only forms.
fn read_only_words(command: &str) -> Option<Vec<String>> {
    if command.chars().any(|c| SHELL_META.contains(c)) {
        return None;
    }
    let words = tokenize(command, false)?;
    let (program, arguments) = words.split_first()?;
    let read_only = match program.as_str() {
        "git" => is_read_only_git(arguments),
        "rg" => is_read_only_rg(arguments),
        other => READ_ONLY.contains(&other),
    };
    read_only.then_some(words)
}

/// Risk of running `command`. Environment overrides can replace programs or
/// make harmless ones run code, so they rule out `ReadOnly`.
pub(crate) fn assess(command: &str, env_overrides: bool) -> Risk {
    if contains_dangerous(command) {
        Risk::Dangerous
    } else if !env_overrides && read_only_words(command).is_some() {
        Risk::ReadOnly
    } else {
        Risk::Write
    }
}

fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

/// The command line that actually runs. Read-only `git` and `rg` calls are
/// pinned so that repository or user configuration cannot make them run code.
pub(crate) fn hardened(command: &str, risk: Risk) -> String {
    if risk != Risk::ReadOnly {
        return command.to_string();
    }
    let Some(words) = read_only_words(command) else {
        return command.to_string();
    };
    let pinned: &[&str] = match words[0].as_str() {
        "git" => &[
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
        ],
        "rg" => &["--no-config"],
        _ => return command.to_string(),
    };
    let mut line = vec![quote(&words[0])];
    line.extend(pinned.iter().map(|word| word.to_string()));
    line.extend(words[1..].iter().map(|word| quote(word)));
    line.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_quotes_escapes_and_operators() {
        assert_eq!(
            tokenize(r#"echo 'a b' "c \"d\"" e\ f ''"#, false).unwrap(),
            ["echo", "a b", "c \"d\"", "e f", ""]
        );
        assert_eq!(
            tokenize("a&&b|c ;(d) 2>&1", true).unwrap(),
            ["a", "&&", "b", "|", "c", ";(", "d", ")", "2", ">&", "1"]
        );
        assert!(tokenize("echo 'open", false).is_none());
    }

    #[test]
    fn read_only_commands() {
        for command in [
            "ls -la",
            "cat src/main.rs",
            "wc -l 'my file'",
            "printenv",
            "printenv MINDCODE_SESSION_ID",
            "git status --short",
            "git branch --show-current",
            "git rev-parse --abbrev-ref HEAD",
            "rg -n -t rust pattern src",
            "rg --files",
        ] {
            assert_eq!(assess(command, false), Risk::ReadOnly, "{command}");
        }
    }

    #[test]
    fn everything_else_writes() {
        for command in [
            "",
            "cargo test",
            "ls | wc -l",
            "cat a > b",
            "echo $HOME",
            "./ls",
            "/bin/ls",
            "git diff",
            "git status --unknown-flag",
            "git branch -D main",
            "rg --pre cat pattern",
            "rg -z pattern",
            "rg --glob '*.rs' pattern",
            "echo '' ''",
            "echo 'unterminated",
        ] {
            assert_eq!(assess(command, false), Risk::Write, "{command}");
        }
        assert_eq!(assess("ls", true), Risk::Write);
    }

    #[test]
    fn dangerous_commands_are_found_behind_wrappers() {
        for command in [
            "rm -rf build",
            "sudo make install",
            "cd x && rm a",
            "ls; /bin/rm a",
            "FOO=1 rm a",
            "echo $(rm -rf /)",
            "echo `kill 1`",
            "echo $(echo $(chmod 777 x))",
            "sh -c 'rm -rf x'",
            "bash -lc \"chown me x\"",
            "env -u HOME X=1 rm a",
            "command -p rm a",
            "(rm a)",
        ] {
            assert_eq!(assess(command, false), Risk::Dangerous, "{command}");
        }
        for command in ["echo rm", "grep kill log.txt", "echo x > rm", "ls 'rm -rf'"] {
            assert_ne!(assess(command, false), Risk::Dangerous, "{command}");
        }
    }

    #[test]
    fn read_only_git_and_rg_are_pinned() {
        assert_eq!(
            hardened("git status --short", Risk::ReadOnly),
            "git --no-pager --no-optional-locks -c core.fsmonitor=false status --short"
        );
        assert_eq!(
            hardened("rg 'a b' src", Risk::ReadOnly),
            "rg --no-config 'a b' src"
        );
        assert_eq!(hardened("ls -la", Risk::ReadOnly), "ls -la");
        assert_eq!(hardened("git status", Risk::Write), "git status");
        assert_eq!(quote("it's"), "'it'\"'\"'s'");
    }
}
