//! Terminal styling, in uv's (and cargo's) palette: headers green, commands and flags bold
//! cyan, placeholders cyan. Only on a terminal, never with `NO_COLOR` or `TERM=dumb`;
//! `CLICOLOR_FORCE=1` forces it (e.g. for a pager).

const HEADER: &str = "1;32";
const LITERAL: &str = "1;36";
const PLACEHOLDER: &str = "36";

/// Whether the output stream gets colors.
pub(crate) fn enabled(stream: impl std::io::IsTerminal) -> bool {
    enabled_with(stream.is_terminal(), |k| std::env::var_os(k))
}

fn enabled_with(is_tty: bool, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    let var = |k: &str| env(k).filter(|v| !v.is_empty());
    if var("NO_COLOR").is_some() {
        return false;
    }
    if var("CLICOLOR_FORCE").is_some_and(|v| v != "0") {
        return true;
    }
    var("TERM").is_none_or(|t| t != "dumb") && is_tty
}

pub(crate) fn paint(on: bool, code: &str, text: &str) -> String {
    if on && !text.is_empty() {
        format!("\x1b[{}m{}\x1b[0m", code, text)
    } else {
        text.to_string()
    }
}

/// A header (`Usage:`, a table's column names), as in help text.
pub(crate) fn header(on: bool, text: &str) -> String {
    paint(on, HEADER, text)
}

/// A literal (a command, a flag, a config key), as in help text.
pub(crate) fn literal(on: bool, text: &str) -> String {
    paint(on, LITERAL, text)
}

/// `code` spans in a message, highlighted (the backticks stay).
pub(crate) fn code_spans(on: bool, text: &str) -> String {
    if !on {
        return text.to_string();
    }
    let mut out = String::new();
    let mut parts = text.split('`');
    out.push_str(parts.next().unwrap_or(""));
    let mut inside = true;
    for p in parts {
        if inside {
            out.push('`');
            out.push_str(&paint(true, LITERAL, p));
            out.push('`');
        } else {
            out.push_str(p);
        }
        inside = !inside;
    }
    // an unpaired backtick: leave the text as it was
    if text.matches('`').count() % 2 == 1 {
        return text.to_string();
    }
    out
}

/// One word of a command line: flags and literals bold cyan, placeholders (NAME, <COMMAND>,
/// SPEC...) cyan, brackets and other words as they are.
fn word(on: bool, w: &str, literal: bool) -> String {
    let start = w
        .find(|c: char| !matches!(c, '[' | '(' | '|'))
        .unwrap_or(w.len());
    let end = w
        .char_indices()
        .rev()
        .find(|&(_, c)| !matches!(c, ']' | ')' | ',' | '.' | '|'))
        .map_or(start, |(i, c)| i + c.len_utf8())
        .max(start);
    let (pre, core, post) = (&w[..start], &w[start..end], &w[end..]);
    let letters = || core.chars().filter(|c| c.is_alphabetic());
    let code = if core.starts_with('-') {
        Some(LITERAL)
    } else if letters().next().is_some() && letters().all(|c| c.is_uppercase()) {
        Some(PLACEHOLDER)
    } else if literal {
        Some(LITERAL)
    } else {
        None
    };
    match code {
        Some(c) => format!("{}{}{}", pre, paint(on, c, core), post),
        None => w.to_string(),
    }
}

/// A command line (`cvenv add [--env NAME] SPEC...`): its first `literals` words are the
/// command itself.
fn command_line(on: bool, s: &str, literals: usize) -> String {
    s.split(' ')
        .enumerate()
        .map(|(i, w)| word(on, w, i < literals))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Help text laid out as cvenv writes it, like uv's: a header is an unindented line ending
/// in `:` (or `Usage: ...`); an entry is an indented line whose name column ends at two or more
/// spaces; an indented line starting with `cvenv ` is an example; anything else is prose.
pub(crate) fn help(on: bool, text: &str) -> String {
    if !on {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        out.push_str(&help_line(body));
        out.push_str(nl);
    }
    out
}

fn help_line(line: &str) -> String {
    let indent = line.len() - line.trim_start().len();
    let rest = &line[indent..];
    if indent == 0 {
        if let Some(sig) = rest.strip_prefix("Usage: ") {
            let cmd_words = sig
                .split(' ')
                .take_while(|w| w.chars().all(|c| c.is_ascii_lowercase() || c == '-'))
                .count();
            return format!(
                "{} {}",
                paint(true, HEADER, "Usage:"),
                command_line(true, sig, cmd_words)
            );
        }
        if rest.ends_with(':') && !rest.contains('`') {
            return paint(true, HEADER, rest);
        }
        return code_spans(true, rest);
    }
    let pad = &line[..indent];
    if rest.starts_with("cvenv ") {
        return format!("{}{}", pad, paint(true, LITERAL, rest));
    }
    match rest.find("  ") {
        Some(gap) => {
            let (name, desc) = rest.split_at(gap);
            // `-n, --env NAME|PATH`, `init`, `CVENV_GPU`: the name column
            format!(
                "{}{}{}",
                pad,
                command_line(true, name, usize::MAX),
                code_spans(true, desc)
            )
        }
        None => format!("{}{}", pad, code_spans(true, rest)),
    }
}

/// clap's help in the same palette.
pub(crate) const CLAP: clap::builder::Styles = {
    use clap::builder::styling::{AnsiColor, Effects};
    clap::builder::Styles::styled()
        .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
        .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
        .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
        .placeholder(AnsiColor::Cyan.on_default())
        .error(AnsiColor::Red.on_default().effects(Effects::BOLD))
        .valid(AnsiColor::Green.on_default().effects(Effects::BOLD))
        .invalid(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
};

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c == '\x1b' {
                for d in it.by_ref() {
                    if d == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn styling_only_adds_colors() {
        let text = "pixi envs\n\nUsage: cvenv add [--env NAME] SPEC...\n\nCommands:\n  init          Create an env (`cvenv init NAME`)\n  -n, --env NAME|PATH  The env\n  The default, `backend = auto`, is fine.\n  cvenv add numpy\n";
        let styled = help(true, text);
        assert_ne!(styled, text);
        assert_eq!(strip(&styled), text);
        assert_eq!(help(false, text), text);
        assert_eq!(
            strip(&code_spans(true, "run `cvenv rebuild` now")),
            "run `cvenv rebuild` now"
        );
        assert_eq!(code_spans(true, "a ` b"), "a ` b"); // unpaired: as is
    }

    #[test]
    fn words_by_kind() {
        let c = |w, lit| word(true, w, lit);
        assert_eq!(
            c("[--env", false),
            format!("[{}", paint(true, LITERAL, "--env"))
        );
        assert_eq!(
            c("NAME]", false),
            format!("{}]", paint(true, PLACEHOLDER, "NAME"))
        );
        assert_eq!(
            c("SPEC...", false),
            format!("{}...", paint(true, PLACEHOLDER, "SPEC"))
        );
        assert_eq!(c("<COMMAND>", false), paint(true, PLACEHOLDER, "<COMMAND>"));
        assert_eq!(c("options]", false), "options]"); // a plain word
        assert_eq!(c("add", true), paint(true, LITERAL, "add"));
    }

    #[test]
    fn multibyte_utf8_words_do_not_panic() {
        assert_eq!(word(true, "café", true), paint(true, LITERAL, "café"));
        assert_eq!(
            word(true, "[CAFÉ]", false),
            format!("[{}]", paint(true, PLACEHOLDER, "CAFÉ"))
        );
        assert_eq!(word(true, "—", false), "—");
        let text = "Usage: cvenv café [NAME—]\n";
        assert_eq!(strip(&help(true, text)), text);
    }

    #[test]
    fn color_env_precedence() {
        let lookup = |pairs: &[(&str, &str)]| {
            let owned: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            move |k: &str| {
                owned
                    .iter()
                    .find(|(ek, _)| ek == k)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        assert!(enabled_with(true, lookup(&[])));
        assert!(!enabled_with(false, lookup(&[])));
        assert!(!enabled_with(true, lookup(&[("TERM", "dumb")])));
        assert!(enabled_with(false, lookup(&[("CLICOLOR_FORCE", "1")])));
        assert!(!enabled_with(false, lookup(&[("CLICOLOR_FORCE", "0")])));
        assert!(!enabled_with(
            true,
            lookup(&[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")])
        ));
        // empty NO_COLOR has no effect per no-color.org
        assert!(enabled_with(true, lookup(&[("NO_COLOR", "")])));
    }

    #[test]
    fn help_sections_and_code_spans() {
        assert_eq!(paint(true, HEADER, ""), "");
        assert_eq!(code_spans(false, "run `cmd`"), "run `cmd`");
        assert_eq!(
            strip(&code_spans(true, "`a` and `b` and ``")),
            "`a` and `b` and ``"
        );
        // unindented line ending with `:` containing backticks is prose, not a header
        let line = "see `cvenv config`:";
        assert!(!help(true, line).starts_with(&format!("\x1b[{}m", HEADER)));
        assert_eq!(strip(&help(true, line)), line);
        // indented example without trailing newline
        let ex = "  cvenv init demo";
        assert_eq!(
            help(true, ex),
            format!("  {}", paint(true, LITERAL, "cvenv init demo"))
        );
    }
}
