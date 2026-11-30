//! Finds the files that a tool call names in its input. `rules` says where.

mod rules;
mod shell_commands;

use std::path::{Path, PathBuf};

use serde_json::Value;
use stash_backend::ToolUse;

use self::rules::{ToolRule, command_rule, tool_rule};
use self::shell_commands::Word;
use crate::read_detection::strategy::{DetectionStrategy, Found};

pub struct ToolInputStrategy;

impl DetectionStrategy for ToolInputStrategy {
    fn name(&self) -> &'static str {
        "tool-input"
    }

    fn find(&self, used: &ToolUse) -> Found {
        let Some(rule) = tool_rule(&used.name) else {
            return Found::default();
        };
        let start = start_dir(used);
        let text = |key: &str| used.input.get(key).and_then(Value::as_str);
        let file = |key: &str| resolve(Path::new(text(key)?), start.as_deref());
        match rule {
            // The output is that file alone.
            ToolRule::ReadsFile { key } => Found {
                paths: file(key).into_iter().collect(),
                complete: true,
                ..Found::default()
            },
            ToolRule::Searches {
                key,
                lines_when: (mode, lines),
            } => Found {
                paths: file(key)
                    .filter(|_| text(mode) == Some(lines))
                    .into_iter()
                    .collect(),
                ..Found::default()
            },
            ToolRule::RunsShell { keys } => command_line(&used.input, keys)
                .map(|line| shell_line(&line, start))
                .unwrap_or_default(),
        }
    }
}

fn start_dir(used: &ToolUse) -> Option<PathBuf> {
    used.input
        .get("workdir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| used.cwd.clone())
}

fn resolve(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        cwd.map(|cwd| cwd.join(path))
    }
}

/// Codex's `shell` sends `["bash", "-lc", line]`.
fn command_line(input: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| match input.get(key)? {
        Value::String(line) => Some(line.clone()),
        Value::Array(argv) => {
            let words: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
            Some(match words.as_slice() {
                [shell, "-c" | "-lc", line, ..] if is_shell(shell) => (*line).to_owned(),
                words => words.join(" "),
            })
        }
        _ => None,
    })
}

fn is_shell(program: &str) -> bool {
    matches!(base_name(program), "sh" | "bash" | "zsh")
}

fn base_name(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

fn shell_line(line: &str, start: Option<PathBuf>) -> Found {
    let mut cwd = start;
    let mut found = Found::default();
    for command in shell_commands::commands(line) {
        if let Some(stdin) = &command.stdin {
            add(stdin, cwd.as_deref(), &mut found);
        }
        let Some((program, args)) = command.words.split_first() else {
            continue;
        };
        let program = base_name(&program.text);
        if program == "cd" {
            cwd = args.first().and_then(|dir| absolute(dir, cwd.as_deref()));
        } else if let Some(rule) = command_rule(program) {
            for file in rule.files(args) {
                add(file, cwd.as_deref(), &mut found);
            }
        }
    }
    found
}

fn add(word: &Word, cwd: Option<&Path>, found: &mut Found) {
    if let Some(path) = absolute(word, cwd) {
        found.paths.push(path);
    } else if let Some((folder, pattern)) = word.glob()
        && let Some(folder) = resolve(Path::new(&folder), cwd)
    {
        found.globs.push((folder, pattern));
    }
}

fn absolute(word: &Word, cwd: Option<&Path>) -> Option<PathBuf> {
    if !word.exact {
        return None;
    }
    resolve(Path::new(&word.text), cwd)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NONE: [&str; 0] = [];

    fn found_in(cwd: Option<&str>, name: &str, input: Value) -> Found {
        ToolInputStrategy.find(&ToolUse {
            name: name.into(),
            input,
            output: None,
            cwd: cwd.map(PathBuf::from),
        })
    }

    fn paths_in(cwd: Option<&str>, name: &str, input: Value) -> Vec<String> {
        found_in(cwd, name, input)
            .paths
            .iter()
            .map(|path| path.display().to_string())
            .collect()
    }

    fn paths(name: &str, input: Value) -> Vec<String> {
        paths_in(None, name, input)
    }

    fn bash(line: &str) -> Vec<String> {
        paths("Bash", json!({ "command": line }))
    }

    #[test]
    fn the_read_tool_reads_its_file_and_explains_the_whole_call() {
        let found = found_in(
            None,
            "Read",
            json!({ "file_path": "/m/sub/b.md", "limit": 20 }),
        );

        assert_eq!(found.paths, [PathBuf::from("/m/sub/b.md")]);
        assert!(found.complete);
        assert!(!found_in(None, "Bash", json!({ "command": "cat /m/a.md" })).complete);
    }

    #[test]
    fn a_shell_cd_sets_the_directory_of_the_commands_after_it() {
        assert_eq!(
            bash("cd /m/sub && cat b.md | head -n 3 c.md; cat ../a.md"),
            ["/m/sub/b.md", "/m/sub/c.md", "/m/sub/../a.md"]
        );
        assert_eq!(
            bash("cat b.md"),
            NONE,
            "a relative path with no directory is not known"
        );
    }

    #[test]
    fn a_relative_path_starts_from_the_directory_of_its_call() {
        let bash = |cwd, line: &str| paths_in(cwd, "Bash", json!({ "command": line }));

        assert_eq!(bash(Some("/m/sub"), "cat b.md"), ["/m/sub/b.md"]);
        assert_eq!(
            bash(Some("/m"), "cd sub && cat c.md"),
            ["/m/sub/c.md"],
            "a cd in the line goes on from the call's directory"
        );
        assert_eq!(
            paths_in(Some("/m/sub"), "Read", json!({ "file_path": "b.md" })),
            ["/m/sub/b.md"]
        );
        assert_eq!(
            paths_in(
                Some("/m/sub"),
                "Grep",
                json!({ "pattern": "x", "path": "b.md", "output_mode": "content" })
            ),
            ["/m/sub/b.md"]
        );
    }

    #[test]
    fn a_codex_workdir_overrides_the_directory_that_capture_recorded() {
        let got = paths_in(
            Some("/elsewhere"),
            "exec_command",
            json!({ "cmd": "cat b.md", "workdir": "/m/sub" }),
        );

        assert_eq!(got, ["/m/sub/b.md"]);
    }

    #[test]
    fn the_value_of_an_option_is_not_a_file() {
        assert_eq!(
            bash("cd /m && head -n 20 a.md && tail -20 sub/b.md"),
            ["/m/a.md", "/m/sub/b.md"]
        );
    }

    #[test]
    fn a_search_reads_its_files_and_a_search_for_paths_only_reads_none() {
        assert_eq!(
            bash("cd /m && grep -n todo a.md"),
            ["/m/a.md"],
            "the pattern is not a file"
        );
        assert_eq!(bash("grep -l todo /m/a.md"), NONE);
        assert_eq!(bash("rg -rl todo /m/a.md"), NONE);
        assert_eq!(
            bash("rg -e todo /m/a.md /m/sub/b.md"),
            ["/m/a.md", "/m/sub/b.md"],
            "with -e, the first operand is a file"
        );
    }

    #[test]
    fn a_word_that_the_shell_would_expand_is_left_for_a_later_strategy() {
        assert_eq!(
            bash("cd /m && cat $F.md sub/*.md \"$HOME/a.md\" ~/a.md"),
            NONE,
            "the file $F.md is not what the shell reads"
        );
        assert_eq!(
            bash("wc -l < /m/a.md"),
            ["/m/a.md"],
            "a < redirection reads its file"
        );
    }

    #[test]
    fn the_grep_tool_reads_a_file_only_in_content_mode() {
        let grep = |input| paths("Grep", input);

        assert_eq!(
            grep(json!({ "pattern": "x", "path": "/m/a.md", "output_mode": "content" })),
            ["/m/a.md"]
        );
        assert_eq!(
            grep(json!({ "pattern": "x", "path": "/m/a.md" })),
            NONE,
            "the default mode shows only the path, which is no read"
        );
        assert_eq!(
            grep(json!({ "pattern": "x" })),
            NONE,
            "a Grep with no path names no file"
        );
    }

    #[test]
    fn each_harness_shell_tool_is_read_from_its_own_input_shape() {
        let line = "cat /m/a.md";

        assert_eq!(
            paths("Bash", json!({ "command": line })),
            ["/m/a.md"],
            "Claude Code"
        );
        assert_eq!(
            paths("exec_command", json!({ "cmd": line })),
            ["/m/a.md"],
            "Codex exec_command"
        );
        assert_eq!(
            paths("shell", json!({ "command": ["bash", "-lc", line] })),
            ["/m/a.md"],
            "Codex shell, as an argument list"
        );
        assert_eq!(
            paths("shell", json!({ "command": line })),
            ["/m/a.md"],
            "Kiro"
        );
        assert_eq!(
            paths("WebSearch", json!({ "command": line })),
            NONE,
            "a tool that is not a shell runs no command"
        );
    }

    fn globs_in(cwd: Option<&str>, line: &str) -> Vec<String> {
        found_in(cwd, "Bash", json!({ "command": line }))
            .globs
            .into_iter()
            .map(|(folder, pattern)| format!("{} {pattern}", folder.display()))
            .collect()
    }

    #[test]
    fn a_glob_is_a_pattern_from_the_directory_of_its_command() {
        assert_eq!(globs_in(None, "cat /m/sub/*.md"), ["/m/sub/ *.md"]);
        assert_eq!(
            globs_in(Some("/m/a*1"), "cat *.md; cd /m && head -n 2 s?b/*.md"),
            ["/m/a*1/ *.md", "/m/ s?b/*.md"],
            "the directory is a folder, not a pattern, though it has a *"
        );
        assert!(
            globs_in(None, "cat *.md").is_empty(),
            "no directory is known"
        );
    }

    #[test]
    fn a_for_loop_reads_each_item_that_its_body_shows() {
        assert_eq!(
            bash("cd /m && for f in a.md sub/b.md; do echo \"== $f\"; cat \"$f\"; done"),
            ["/m/a.md", "/m/sub/b.md"]
        );
        assert_eq!(
            globs_in(Some("/m"), "for f in sub/*.md; do cat \"$f\"; done"),
            ["/m/sub/ *.md"]
        );
        assert_eq!(
            bash("cd /m && for f in $(grep -l x *.md); do cat \"$f\"; done"),
            NONE,
            "the output of a substitution is not known"
        );
    }
}
