//! Shell globs with `*` and `?`. A `\` makes the next character literal. As
//! in a shell, neither matches a `/`, or a `.` that starts a name.

pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '*' | '?' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Whether the relative `path` matches `pattern`.
pub(crate) fn matches(pattern: &str, path: &str) -> bool {
    let tokens = tokens(pattern);
    let path: Vec<char> = path.chars().collect();
    let starts_name = |at: usize| {
        at.checked_sub(1)
            .is_none_or(|before| path.get(before) == Some(&'/'))
    };
    // A `.` that starts a name matches only a `.` that starts a pattern name.
    let starts_pattern_name = |at: usize| {
        at.checked_sub(1)
            .is_none_or(|before| matches!(tokens.get(before), Some(Token::Char('/'))))
    };
    let wild = |at: usize| {
        path.get(at)
            .is_some_and(|&c| c != '/' && !(c == '.' && starts_name(at)))
    };
    let (mut p, mut n) = (0, 0);
    // The last `*`, and where in `path` it stopped.
    let mut star: Option<(usize, usize)> = None;
    while let Some(&c) = path.get(n) {
        match tokens.get(p) {
            Some(Token::Star) => {
                star = Some((p, n));
                p += 1;
                continue;
            }
            Some(Token::Any) if wild(n) => {
                p += 1;
                n += 1;
                continue;
            }
            Some(Token::Char(want))
                if *want == c && (c != '.' || !starts_name(n) || starts_pattern_name(p)) =>
            {
                p += 1;
                n += 1;
                continue;
            }
            _ => {}
        }
        let Some((star_at, from)) = star.filter(|(_, from)| wild(*from)) else {
            return false;
        };
        p = star_at + 1;
        n = from + 1;
        star = Some((star_at, n));
    }
    tokens
        .iter()
        .skip(p)
        .all(|token| matches!(token, Token::Star))
}

enum Token {
    Char(char),
    Any,
    Star,
}

fn tokens(pattern: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => Token::Char(chars.next().unwrap_or('\\')),
            '*' => Token::Star,
            '?' => Token::Any,
            c => Token::Char(c),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_matches_as_a_shell_glob_does() {
        let cases: &[(&str, &str, bool)] = &[
            ("*.md", "a.md", true),
            ("*.md", "a.txt", false),
            ("*.md", ".hidden.md", false),
            ("*.md", ".md", false),
            ("*/*.md", "sub/.md", false),
            ("*.*", ".x", false),
            ("a/.*", "a/.x", true),
            ("*", "", true),
            (".*.md", ".hidden.md", true),
            ("*.md", "sub/a.md", false),
            ("*/*.md", "sub/a.md", true),
            ("*/*.md", "sub/.a.md", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("a?c", "a/c", false),
            ("?md", ".md", false),
            ("2026-*__*color*", "2026-06-02__the-favorite-color.md", true),
            (r"\*.md", "*.md", true),
            (r"\*.md", "a.md", false),
            ("**x", "abx", true),
        ];
        for (pattern, path, want) in cases {
            assert_eq!(matches(pattern, path), *want, "{pattern} {path}");
        }
    }
}
