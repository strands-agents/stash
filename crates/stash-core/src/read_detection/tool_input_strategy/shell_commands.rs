//! A small shell parser. It splits a command line into its simple commands,
//! and never runs anything. It expands only the variable of a `for` loop
//! over a list that it knows.

use crate::read_detection::glob;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Word {
    pub(crate) text: String,
    /// False when the shell would expand the word: a `$`, a backtick, a leading
    /// `~`, or a glob outside quotes.
    pub(crate) exact: bool,
    parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    /// A `*` or a `?` outside quotes.
    Glob(String),
    Var(String),
    /// What the parser cannot know: `$(…)`, a backtick, `$1`, or a leading `~`.
    Unknown(String),
}

impl Word {
    fn new(parts: Vec<Part>) -> Word {
        let text = parts
            .iter()
            .map(|part| match part {
                Part::Text(text) | Part::Glob(text) | Part::Unknown(text) => text.clone(),
                Part::Var(name) => format!("${name}"),
            })
            .collect();
        let exact = parts.iter().all(|part| matches!(part, Part::Text(_)));
        Word { text, exact, parts }
    }

    /// The word as a glob: the folder before its first glob, and the
    /// pattern from there. `None` when it has no glob, or a part that the
    /// shell would change in another way.
    pub(crate) fn glob(&self) -> Option<(String, String)> {
        let mut literal = String::new();
        let mut pattern: Option<String> = None;
        for part in &self.parts {
            match (part, pattern.as_mut()) {
                (Part::Text(text), None) => literal.push_str(text),
                (Part::Text(text), Some(pattern)) => pattern.push_str(&glob::escape(text)),
                (Part::Glob(text), None) => pattern = Some(text.clone()),
                (Part::Glob(text), Some(pattern)) => pattern.push_str(text),
                (Part::Var(_) | Part::Unknown(_), _) => return None,
            }
        }
        let pattern = pattern?;
        let (folder, name) = match literal.rsplit_once('/') {
            Some((folder, name)) => (format!("{folder}/"), name),
            None => (String::new(), literal.as_str()),
        };
        Some((folder, glob::escape(name) + &pattern))
    }

    fn uses(&self, name: &str) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, Part::Var(var) if var == name))
    }

    fn with(&self, name: &str, value: &Word) -> Word {
        let mut parts = Vec::new();
        for part in &self.parts {
            match part {
                Part::Var(var) if var == name => parts.extend(value.parts.iter().cloned()),
                part => parts.push(part.clone()),
            }
        }
        Word::new(parts)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Command {
    pub(crate) words: Vec<Word>,
    pub(crate) stdin: Option<Word>,
}

/// Words that come before a program, or end a compound command.
const KEYWORDS: [&str; 14] = [
    "do", "done", "then", "else", "elif", "fi", "esac", "if", "while", "until", "!", "{", "}",
    "time",
];

/// Programs that run the command after them, with their options that take a
/// value.
const WRAPPERS: [(&str, &[&str]); 7] = [
    ("env", &["-u", "-C", "-S"]),
    ("sudo", &["-u", "-g", "-C", "-D", "-h", "-p", "-U"]),
    ("command", &[]),
    ("nohup", &[]),
    ("exec", &["-a"]),
    ("nice", &["-n"]),
    ("timeout", &["-k", "-s"]),
];

/// The commands in a `$(…)` or backticks come after the command that holds
/// them.
pub(crate) fn commands(line: &str) -> Vec<Command> {
    commands_within(line, 0)
}

/// Deeper substitutions are not parsed, so that a line from a transcript
/// cannot overflow the stack. Their words are not exact already.
const MAX_NESTING: usize = 8;

/// The most copies of one command that the values of its loop variables
/// make.
const MAX_COPIES: usize = 64;

fn commands_within(line: &str, depth: usize) -> Vec<Command> {
    let mut nested = Vec::new();
    let mut out = Vec::new();
    let mut command = Command::default();
    let mut redirect: Option<Redirect> = None;
    for token in tokens(line, &mut nested) {
        match token {
            Token::Operator => {
                out.push(std::mem::take(&mut command));
                redirect = None;
            }
            Token::Redirect(kind) => redirect = Some(kind),
            Token::Word(word) => match redirect.take() {
                Some(Redirect::In) => command.stdin = Some(word),
                Some(Redirect::Out) => {}
                None => command.words.push(word),
            },
        }
    }
    out.push(command);
    let mut out = in_loops(out);
    if depth < MAX_NESTING {
        for inner in nested {
            out.extend(commands_within(&inner, depth + 1));
        }
    }
    out
}

/// The simple commands of `raw`, with the variable of each `for` loop over
/// a list replaced by each item of the list.
fn in_loops(raw: Vec<Command>) -> Vec<Command> {
    // One entry for each open loop: the variable and the items of a `for`.
    let mut loops: Vec<Option<(String, Vec<Word>)>> = Vec::new();
    let mut out = Vec::new();
    for command in raw {
        // `do for f in …` opens a loop in the body of another.
        let start = command
            .words
            .iter()
            .position(|word| !matches!(word.text.as_str(), "do" | "then" | "else" | "{" | "!"))
            .unwrap_or(command.words.len());
        match command.words.get(start).map(|word| word.text.as_str()) {
            Some("for" | "select") => {
                loops.push(binding(command.words.get(start..).unwrap_or_default()));
                continue;
            }
            Some("while" | "until") => loops.push(None),
            Some("done") => {
                loops.pop();
            }
            _ => {}
        }
        if let Some(command) = simple(command) {
            out.extend(bound(command, &loops));
        }
    }
    out
}

/// The variable and the items of `for NAME in ITEM...`.
fn binding(header: &[Word]) -> Option<(String, Vec<Word>)> {
    match header {
        [_, name, keyword, items @ ..] if keyword.text == "in" && is_name(&name.text) => {
            Some((name.text.clone(), items.to_vec()))
        }
        _ => None,
    }
}

/// `command` once for each value of the loop variables that it uses. The
/// innermost loop goes first, so it wins over an outer loop of its name.
fn bound(command: Command, loops: &[Option<(String, Vec<Word>)>]) -> Vec<Command> {
    let mut out = vec![command];
    for (name, items) in loops.iter().rev().flatten() {
        let uses = |command: &Command| {
            command
                .words
                .iter()
                .chain(&command.stdin)
                .any(|word| word.uses(name))
        };
        if !out.iter().any(uses) {
            continue;
        }
        out = out
            .iter()
            .flat_map(|command| {
                items.iter().map(move |item| Command {
                    words: command
                        .words
                        .iter()
                        .map(|word| word.with(name, item))
                        .collect(),
                    stdin: command.stdin.as_ref().map(|word| word.with(name, item)),
                })
            })
            .take(MAX_COPIES)
            .collect();
    }
    out
}

fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Drops the keywords, assignments, and wrappers before the program. The
/// header of a `for`, `case`, or `select` runs no program.
fn simple(mut command: Command) -> Option<Command> {
    let mut start = 0;
    while let Some(word) = command.words.get(start) {
        let text = word.text.as_str();
        if matches!(text, "for" | "case" | "select") {
            return None;
        }
        if KEYWORDS.contains(&text) || is_assignment(text) {
            start += 1;
        } else if let Some((_, with_value)) = WRAPPERS.iter().find(|(name, _)| *name == text) {
            start = past_wrapper(&command.words, start + 1, with_value, text == "timeout");
        } else {
            break;
        }
    }
    command.words.drain(..start.min(command.words.len()));
    (!command.words.is_empty() || command.stdin.is_some()).then_some(command)
}

/// `timeout` also takes a duration before its command.
fn past_wrapper(words: &[Word], mut at: usize, with_value: &[&str], duration: bool) -> usize {
    while let Some(word) = words.get(at) {
        let text = word.text.as_str();
        if with_value.contains(&text) {
            at += 2;
        } else if text.starts_with('-') || is_assignment(text) {
            at += 1;
        } else {
            break;
        }
    }
    if duration { at + 1 } else { at }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| is_name(name))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Redirect {
    In,
    Out,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(Word),
    Operator,
    Redirect(Redirect),
}

fn tokens(line: &str, nested: &mut Vec<String>) -> Vec<Token> {
    let chars: Vec<char> = line.chars().collect();
    let mut lexer = Lexer {
        chars: &chars,
        at: 0,
        out: Vec::new(),
        parts: Vec::new(),
        started: false,
        heredocs: Vec::new(),
    };
    while let Some(c) = lexer.next() {
        lexer.take(c, nested);
    }
    lexer.end_word();
    fold_fd_redirects(lexer.out)
}

struct Lexer<'a> {
    chars: &'a [char],
    at: usize,
    out: Vec<Token>,
    parts: Vec<Part>,
    started: bool,
    /// Here-document delimiters. Their bodies start at the next newline.
    heredocs: Vec<String>,
}

impl Lexer<'_> {
    fn next(&mut self) -> Option<char> {
        let c = self.chars.get(self.at).copied();
        self.at += 1;
        c
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn take(&mut self, c: char, nested: &mut Vec<String>) {
        match c {
            '\'' => {
                self.started = true;
                let quoted = self.until('\'');
                self.text(&quoted);
            }
            '"' => self.double_quoted(nested),
            '\\' => {
                self.started = true;
                if let Some(c) = self.next() {
                    self.text(&c.to_string());
                }
            }
            '#' if !self.started => self.skip_line(),
            // `$'…'` and `$"…"` change their text.
            '$' if matches!(self.peek(), Some('\'' | '"')) => self.unknown("$"),
            '$' => self.dollar(nested),
            '`' => {
                nested.push(self.until('`'));
                self.unknown("");
            }
            '\n' => {
                self.end_word();
                self.out.push(Token::Operator);
                self.skip_heredoc_bodies();
            }
            c if c.is_whitespace() => self.end_word(),
            ';' | '&' | '|' | '(' | ')' => {
                self.end_word();
                // `&&`, `||`, and `;;` are one operator.
                if self.peek() == Some(c) {
                    self.next();
                }
                self.out.push(Token::Operator);
            }
            '<' => self.input_redirect(),
            '>' => {
                self.end_word();
                // `>>` and `>&` are one redirection.
                if matches!(self.peek(), Some('>' | '&')) {
                    self.next();
                }
                self.out.push(Token::Redirect(Redirect::Out));
            }
            '~' if !self.started => self.unknown("~"),
            '*' | '?' => self.glob(&c.to_string()),
            c => self.text(&c.to_string()),
        }
    }

    fn double_quoted(&mut self, nested: &mut Vec<String>) {
        self.started = true;
        while let Some(c) = self.next() {
            match c {
                '"' => break,
                '\\' => {
                    if let Some(c) = self.next() {
                        self.text(&c.to_string());
                    }
                }
                '$' => self.dollar(nested),
                '`' => {
                    nested.push(self.until('`'));
                    self.unknown("");
                }
                c => self.text(&c.to_string()),
            }
        }
    }

    /// What follows a `$`: a command substitution, a variable, or a `$`.
    fn dollar(&mut self, nested: &mut Vec<String>) {
        match self.peek() {
            Some('(') => {
                self.next();
                nested.push(self.until_close());
                self.unknown("");
            }
            Some('{') => {
                self.next();
                let inner = self.until('}');
                if is_name(&inner) {
                    self.var(inner);
                } else {
                    // `${X:-$(cat a.md)}` can still run a command.
                    self.unknown(&format!("${{{inner}}}"));
                    nested.push(inner);
                }
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let mut name = String::new();
                while let Some(c) = self
                    .peek()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                {
                    self.next();
                    name.push(c);
                }
                self.var(name);
            }
            Some(c) if c.is_ascii_digit() || "@*#?-$!".contains(c) => {
                self.next();
                self.unknown(&format!("${c}"));
            }
            _ => self.text("$"),
        }
    }

    fn text(&mut self, text: &str) {
        self.started = true;
        match self.parts.last_mut() {
            Some(Part::Text(last)) => last.push_str(text),
            _ => self.parts.push(Part::Text(text.to_owned())),
        }
    }

    fn glob(&mut self, text: &str) {
        self.started = true;
        self.parts.push(Part::Glob(text.to_owned()));
    }

    fn var(&mut self, name: String) {
        self.started = true;
        self.parts.push(Part::Var(name));
    }

    fn unknown(&mut self, text: &str) {
        self.started = true;
        self.parts.push(Part::Unknown(text.to_owned()));
    }

    /// `<`, `<<`, `<<-`, or `<<<`.
    fn input_redirect(&mut self) {
        self.end_word();
        if self.peek() != Some('<') {
            self.out.push(Token::Redirect(Redirect::In));
            return;
        }
        self.next();
        if self.peek() == Some('<') {
            // A here-string is text, not a file.
            self.next();
            self.out.push(Token::Redirect(Redirect::Out));
            return;
        }
        if self.peek() == Some('-') {
            self.next();
        }
        while self.peek().is_some_and(|c| c == ' ' || c == '\t') {
            self.next();
        }
        let mut delimiter = String::new();
        while let Some(c) = self.peek() {
            if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') {
                break;
            }
            self.next();
            if c != '\'' && c != '"' && c != '\\' {
                delimiter.push(c);
            }
        }
        self.heredocs.push(delimiter);
    }

    /// Up to the `)` that closes the `$(`.
    fn until_close(&mut self) -> String {
        let mut depth = 1;
        let mut text = String::new();
        while let Some(c) = self.next() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            text.push(c);
        }
        text
    }

    fn until(&mut self, end: char) -> String {
        let mut text = String::new();
        while let Some(c) = self.next() {
            if c == end {
                break;
            }
            text.push(c);
        }
        text
    }

    fn skip_line(&mut self) {
        while self.peek().is_some_and(|c| c != '\n') {
            self.next();
        }
    }

    fn skip_heredoc_bodies(&mut self) {
        for delimiter in std::mem::take(&mut self.heredocs) {
            loop {
                let line = self.until('\n');
                if line.trim_start_matches('\t') == delimiter || self.peek().is_none() {
                    break;
                }
            }
        }
    }

    fn end_word(&mut self) {
        if self.started {
            let parts = std::mem::take(&mut self.parts);
            self.out.push(Token::Word(Word::new(parts)));
        }
        self.started = false;
    }
}

/// In `2>file` and `2>&1`, the `2` is a file descriptor, not an argument.
fn fold_fd_redirects(tokens: Vec<Token>) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    for token in tokens {
        if matches!(token, Token::Redirect(_))
            && let Some(Token::Word(word)) = out.last()
            && !word.text.is_empty()
            && word.text.chars().all(|c| c.is_ascii_digit())
        {
            out.pop();
        }
        out.push(token);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<Vec<String>> {
        commands(line)
            .iter()
            .map(|command| command.words.iter().map(|word| word.text.clone()).collect())
            .collect()
    }

    #[test]
    fn operators_split_a_line_into_its_simple_commands() {
        assert_eq!(
            words("cd /m && cat a.md | head -5; grep x b.md || true & echo done"),
            [
                vec!["cd", "/m"],
                vec!["cat", "a.md"],
                vec!["head", "-5"],
                vec!["grep", "x", "b.md"],
                vec!["true"],
                vec!["echo", "done"],
            ]
        );
    }

    #[test]
    fn quotes_and_escapes_make_one_word_and_keep_it_exact() {
        let got = commands(r#"cat 'my notes.md' "a b.md" c\ d.md"#);
        let texts: Vec<&str> = got[0].words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["cat", "my notes.md", "a b.md", "c d.md"]);
        assert!(got[0].words.iter().all(|word| word.exact));
    }

    #[test]
    fn a_word_that_the_shell_would_expand_is_not_exact() {
        let got = commands(r#"cat $F "$HOME/a" `ls` *.md ~/b.md '*.md' $'a.md'"#);
        let exact: Vec<bool> = got[0].words.iter().map(|word| word.exact).collect();
        assert_eq!(
            exact,
            [true, false, false, false, false, false, true, false]
        );
    }

    #[test]
    fn a_redirection_reads_its_input_file_and_drops_its_output_file() {
        let got = commands("wc -l < a.md > out.txt 2>&1");
        assert_eq!(words("wc -l < a.md > out.txt 2>&1"), [vec!["wc", "-l"]]);
        assert_eq!(
            got[0].stdin.as_ref().map(|word| word.text.as_str()),
            Some("a.md")
        );
        assert_eq!(
            words("cat a.md >> log.txt 2> err.txt"),
            [vec!["cat", "a.md"]]
        );
    }

    #[test]
    fn a_loop_runs_the_commands_of_its_body_and_its_header_runs_none() {
        assert_eq!(
            words(r#"for f in $(grep -rl x .); do echo "=== $f"; cat "$f"; done"#),
            [
                vec!["echo", "=== "],
                vec!["cat", ""],
                vec!["grep", "-rl", "x", "."],
            ],
            "the substitution runs too, and its output is not known"
        );
        assert_eq!(
            words("if test -f a.md; then cat a.md; else head b.md; fi"),
            [
                vec!["test", "-f", "a.md"],
                vec!["cat", "a.md"],
                vec!["head", "b.md"]
            ]
        );
    }

    #[test]
    fn assignments_and_wrappers_before_a_program_are_not_the_program() {
        assert_eq!(words("LC_ALL=C sort a.md"), [vec!["sort", "a.md"]]);
        assert_eq!(words("env -i X=1 cat a.md"), [vec!["cat", "a.md"]]);
        assert_eq!(words("sudo -u bob cat a.md"), [vec!["cat", "a.md"]]);
        assert_eq!(words("timeout -s KILL 5 cat a.md"), [vec!["cat", "a.md"]]);
        assert_eq!(words("nice -n 10 nohup cat a.md"), [vec!["cat", "a.md"]]);
    }

    #[test]
    fn a_comment_and_a_heredoc_body_are_not_commands() {
        assert_eq!(words("cat a.md # then cat b.md"), [vec!["cat", "a.md"]]);
        assert_eq!(
            words("cat <<'EOF' > out.md\ncat b.md\nEOF\nhead c.md"),
            [vec!["cat"], vec!["head", "c.md"]]
        );
        assert_eq!(
            words("grep x <<< 'cat a.md'"),
            [vec!["grep", "x"]],
            "a here-string is text, not a file"
        );
    }

    #[test]
    fn a_command_substitution_runs_its_commands_too() {
        let got = commands("echo $(cat a.md) `head b.md`");
        let first: Vec<(&str, bool)> = got[0]
            .words
            .iter()
            .map(|word| (word.text.as_str(), word.exact))
            .collect();

        assert_eq!(first, [("echo", true), ("", false), ("", false)]);
        assert_eq!(
            words("echo $(cat a.md) `head b.md`")[1..],
            [vec!["cat", "a.md"], vec!["head", "b.md"]]
        );
        assert!(
            words(r#"echo "${X:-$(cat a.md)}""#).contains(&vec!["cat".into(), "a.md".into()]),
            "a substitution in a ${{…}} runs too"
        );
    }

    #[test]
    fn a_deeply_nested_substitution_does_not_overflow_the_stack() {
        let line = format!("{}cat a.md{}", "$(".repeat(10_000), ")".repeat(10_000));

        let got = commands(&line);

        assert!(got.len() <= MAX_NESTING + 1, "{}", got.len());
    }

    #[test]
    fn a_for_loop_runs_its_body_once_for_each_item_of_its_list() {
        assert_eq!(
            words(r#"for f in a.md "b c.md"; do echo "== $f"; cat "$f"; done; cat $f"#),
            [
                vec!["echo", "== a.md"],
                vec!["echo", "== b c.md"],
                vec!["cat", "a.md"],
                vec!["cat", "b c.md"],
                vec!["cat", "$f"],
            ],
            "the variable is bound only inside the loop"
        );
        assert_eq!(
            words("for d in x y; do for f in 1 2; do head ${d}/$f.md; done; done"),
            [
                vec!["head", "x/1.md"],
                vec!["head", "y/1.md"],
                vec!["head", "x/2.md"],
                vec!["head", "y/2.md"],
            ]
        );
        assert_eq!(
            words("for f in a b; do while read l; do echo; done; cat $f; done"),
            [
                vec!["read", "l"],
                vec!["echo"],
                vec!["cat", "a"],
                vec!["cat", "b"]
            ],
            "the done of an inner while loop does not end the for loop"
        );
        assert_eq!(
            words("for f in a; do for f in b; do cat $f; done; done"),
            [vec!["cat", "b"]],
            "an inner loop of the same name wins"
        );
        assert_eq!(
            words("select f in a; do ! cat $f; done"),
            [vec!["cat", "a"]],
            "select binds as for does, and a ! is not the program"
        );
        assert_eq!(
            words(
                "for f in a; do until false; do echo; done; ! while true; do :; done; cat $f; done"
            ),
            [
                vec!["false"],
                vec!["echo"],
                vec!["true"],
                vec![":"],
                vec!["cat", "a"]
            ],
            "until and ! while open loops of their own, so their done does not end the for"
        );
        let five = "1 2 3 4 5";
        let line = format!(
            "for a in {five}; do for b in {five}; do for c in {five}; do cat $a$b$c; done; done; done"
        );
        assert_eq!(
            commands(&line).len(),
            MAX_COPIES,
            "125 copies are cut to the bound"
        );
    }

    #[test]
    fn a_glob_outside_quotes_is_a_pattern_and_a_quoted_one_is_text() {
        let glob = |line: &str| commands(line)[0].words[1].glob();
        let at = |folder: &str, pattern: &str| Some((folder.to_owned(), pattern.to_owned()));

        assert_eq!(glob("cat sub/*.md"), at("sub/", "*.md"));
        assert_eq!(glob("cat /m/a*/x?.md"), at("/m/", "a*/x?.md"));
        assert_eq!(glob("cat *.md"), at("", "*.md"));
        assert_eq!(
            glob("cat 'a*'*.md"),
            at("", r"a\**.md"),
            "a quoted * is text"
        );
        assert_eq!(
            glob("cat *'*'.md"),
            at("", r"*\*.md"),
            "a quoted * after a glob is text too"
        );
        assert_eq!(glob("cat a.md"), None, "no glob");
        assert_eq!(glob("cat [ab].md"), None, "a class is not a glob here");
        assert_eq!(glob("cat $1/*.md"), None, "a parameter is not known");
        assert_eq!(glob("cat ~/*.md"), None, "a home folder is not known");
        assert_eq!(glob("cat $(pwd)/*.md"), None);
        assert_eq!(glob("cat $D/*.md"), None, "a variable that is not known");
        assert_eq!(
            words("for f in sub/*.md; do cat \"$f\"; done")[0][1],
            "sub/*.md"
        );
        assert_eq!(
            commands("for f in sub/*.md; do cat \"$f\"; done")[0].words[1].glob(),
            at("sub/", "*.md"),
            "a loop over a glob reads what the glob matches"
        );
    }
}
