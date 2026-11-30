//! Which parts of a tool call's input are files. A new tool or command is one
//! entry here.

use super::shell_commands::Word;

pub(crate) enum ToolRule {
    /// Shows the file at `key` and nothing else.
    ReadsFile { key: &'static str },
    /// Shows lines of the file only when `lines_when` is set. Else it shows only
    /// paths.
    Searches {
        key: &'static str,
        lines_when: (&'static str, &'static str),
    },
    /// Runs the command line at the first of `keys` that the input has.
    RunsShell { keys: &'static [&'static str] },
}

/// Claude Code: `Read`, `Grep`, `Bash`. Kiro: `shell`, `execute_bash`.
/// Codex: `shell`, `exec_command`.
const TOOL_RULES: &[(&[&str], ToolRule)] = &[
    (&["Read"], ToolRule::ReadsFile { key: "file_path" }),
    (
        &["Grep"],
        ToolRule::Searches {
            key: "path",
            lines_when: ("output_mode", "content"),
        },
    ),
    (
        &["Bash", "shell", "exec_command", "execute_bash"],
        ToolRule::RunsShell {
            keys: &["command", "cmd"],
        },
    ),
];

pub(crate) fn tool_rule(name: &str) -> Option<&'static ToolRule> {
    TOOL_RULES
        .iter()
        .find(|(names, _)| names.contains(&name))
        .map(|(_, rule)| rule)
}

pub(crate) struct CommandRule {
    programs: &'static [&'static str],
    /// Options that take the next argument, such as `-n` in `head -n 20`.
    options_with_value: &'static [&'static str],
    leading: Leading,
    /// Options that show only paths or counts, such as `grep -l`. A short option
    /// also counts in a cluster, such as `-rl`.
    no_content: &'static [&'static str],
}

enum Leading {
    /// `cat FILE...`
    None,
    /// `grep PATTERN FILE...`, unless an `unless` option gave the pattern:
    /// `grep -e PATTERN FILE...`.
    One { unless: &'static [&'static str] },
}

const SEARCH_OPTIONS_WITH_VALUE: &[&str] = &[
    "-e",
    "-f",
    "-m",
    "-A",
    "-B",
    "-C",
    "-g",
    "-t",
    "-T",
    "--regexp",
    "--file",
    "--max-count",
    "--context",
    "--after-context",
    "--before-context",
    "--glob",
    "--type",
    "--type-not",
    "--include",
    "--exclude",
];

const COMMAND_RULES: &[CommandRule] = &[
    CommandRule {
        programs: &["cat", "less", "more", "nl", "bat"],
        options_with_value: &[],
        leading: Leading::None,
        no_content: &[],
    },
    CommandRule {
        programs: &["head", "tail"],
        options_with_value: &["-n", "-c", "--lines", "--bytes"],
        leading: Leading::None,
        no_content: &[],
    },
    CommandRule {
        programs: &["grep", "egrep", "fgrep", "rg", "ugrep"],
        options_with_value: SEARCH_OPTIONS_WITH_VALUE,
        leading: Leading::One {
            unless: &["-e", "-f", "--regexp", "--file"],
        },
        no_content: &[
            "-l",
            "-L",
            "-c",
            "--files-with-matches",
            "--files-without-match",
            "--count",
            "--files",
        ],
    },
    CommandRule {
        programs: &["sed"],
        options_with_value: &["-e", "-f", "--expression", "--file"],
        leading: Leading::One {
            unless: &["-e", "-f", "--expression", "--file"],
        },
        no_content: &[],
    },
    CommandRule {
        programs: &["awk", "gawk"],
        options_with_value: &["-f", "-v", "-F"],
        leading: Leading::One { unless: &["-f"] },
        no_content: &[],
    },
];

pub(crate) fn command_rule(program: &str) -> Option<&'static CommandRule> {
    COMMAND_RULES
        .iter()
        .find(|rule| rule.programs.contains(&program))
}

impl CommandRule {
    /// Empty when an option shows no file content.
    pub(crate) fn files<'a>(&self, args: &'a [Word]) -> Vec<&'a Word> {
        let mut operands: Vec<&Word> = Vec::new();
        let mut leading_given = false;
        let mut words = args.iter();
        while let Some(word) = words.next() {
            let text = word.text.as_str();
            if text == "--" {
                operands.extend(words);
                break;
            }
            if !text.starts_with('-') || text == "-" {
                operands.push(word);
                continue;
            }
            let name = text.split_once('=').map_or(text, |(name, _)| name);
            if self.shows_no_content(name) {
                return Vec::new();
            }
            if let Leading::One { unless } = self.leading
                && unless.contains(&name)
            {
                leading_given = true;
            }
            if self.options_with_value.contains(&text) {
                words.next();
            }
        }
        match self.leading {
            Leading::One { .. } if !leading_given => operands.into_iter().skip(1).collect(),
            _ => operands,
        }
    }

    fn shows_no_content(&self, option: &str) -> bool {
        if self.no_content.contains(&option) {
            return true;
        }
        let Some(flags) = option
            .strip_prefix('-')
            .filter(|flags| !flags.starts_with('-'))
        else {
            return false;
        };
        for flag in flags.chars() {
            let short =
                |options: &[&str]| options.iter().any(|o| o.len() == 2 && o.ends_with(flag));
            if short(self.no_content) {
                return true;
            }
            // The rest of the cluster is the value of this option: `-gfoo.lock`.
            if short(self.options_with_value) {
                return false;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::super::shell_commands::commands;
    use super::*;

    fn named(line: &str) -> Vec<String> {
        let command = commands(line).into_iter().next().unwrap();
        let (program, args) = command.words.split_first().unwrap();
        command_rule(&program.text)
            .map(|rule| {
                rule.files(args)
                    .into_iter()
                    .map(|word| word.text.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn each_command_rule_names_the_files_that_its_command_shows() {
        let examples: &[(&str, &[&str])] = &[
            ("cat a.md b.md", &["a.md", "b.md"]),
            ("cat -n a.md", &["a.md"]),
            ("bat --plain a.md", &["a.md"]),
            ("head -n 20 a.md", &["a.md"]),
            ("head --lines 20 a.md", &["a.md"]),
            ("tail -20 a.md", &["a.md"]),
            ("grep todo a.md", &["a.md"]),
            ("grep -n -A 3 todo a.md", &["a.md"]),
            ("grep -e todo a.md b.md", &["a.md", "b.md"]),
            ("grep --regexp=todo a.md", &["a.md"]),
            ("grep -- -x a.md", &["a.md"]),
            ("rg -i todo a.md", &["a.md"]),
            ("rg -gfoo.lock todo a.md", &["a.md"]),
            ("ugrep -rn todo a.md", &["a.md"]),
            ("sed -n 1,5p a.md", &["a.md"]),
            ("sed -e s/a/b/ a.md", &["a.md"]),
            ("awk '{print $1}' a.md", &["a.md"]),
            ("awk -F : -f prog.awk a.md", &["a.md"]),
        ];

        for (line, files) in examples {
            assert_eq!(named(line), *files, "{line}");
        }
    }

    #[test]
    fn a_command_that_shows_only_paths_or_counts_names_no_file() {
        for line in [
            "grep -l todo a.md",
            "grep -c todo a.md",
            "rg -rl todo a.md",
            "rg --files-with-matches todo a.md",
            "rg --files a.md",
            "wc -l a.md",
        ] {
            assert_eq!(named(line), Vec::<String>::new(), "{line}");
        }
    }

    #[test]
    fn each_tool_has_at_most_one_rule() {
        let mut names: Vec<&str> = TOOL_RULES
            .iter()
            .flat_map(|(names, _)| names.iter().copied())
            .collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();

        assert_eq!(names.len(), count);
    }
}
