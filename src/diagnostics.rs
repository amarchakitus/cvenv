//! Stderr messages and errors with recovery hints.

/// A status line on stderr: the prefix in `code`, `code` spans in the message highlighted.
fn message(code: &str, prefix: &str, msg: &str) {
    let on = crate::style::enabled(std::io::stderr());
    eprintln!(
        "{} {}",
        crate::style::paint(on, code, prefix),
        crate::style::code_spans(on, msg)
    );
}

pub(crate) fn info(msg: &str) {
    message("1;34", "cvenv:", msg);
}

pub(crate) fn warn(msg: &str) {
    message("1;33", "cvenv: warning:", msg);
}

fn error_line(msg: &str) {
    message("1;31", "cvenv: error:", msg);
}

/// What to do about the preceding error or warning, on a line of its own.
pub(crate) fn hint(msg: &str) {
    message("1;36", "cvenv: hint:", msg);
}

/// A warning with a suggested fix.
pub(crate) fn warn_hint(msg: &str, fix: &str) {
    warn(msg);
    hint(fix);
}

/// An error with a suggested fix: `main` prints the message as the error and the fix as a
/// `hint:` line (keeps error messages to what went wrong).
#[derive(Debug)]
pub(crate) struct Hinted {
    pub msg: String,
    pub hint: String,
}

impl std::fmt::Display for Hinted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Hinted {}

pub(crate) fn hinted(msg: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Hinted {
        msg: msg.into(),
        hint: hint.into(),
    })
}

/// `bail!` with a hint: `bail_hint!(HINT, "format", args...)`.
#[macro_export]
macro_rules! bail_hint {
    ($hint:expr, $($arg:tt)+) => {
        return Err($crate::diagnostics::hinted(format!($($arg)+), $hint))
    };
}

/// Print an error (and its hint, if any) for `main`.
pub(crate) fn report(e: &anyhow::Error) {
    error_line(&format!("{:#}", e));
    if let Some(h) = e.downcast_ref::<Hinted>() {
        hint(&h.hint);
    }
}

/// Print an error and its fix, and exit with `code` (for user-facing usage errors).
pub(crate) fn die_hint(msg: &str, fix: &str, code: i32) -> ! {
    error_line(msg);
    hint(fix);
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hints_survive_context() {
        let e = hinted("no env selected", "pass --env NAME").context("cvenv run");
        assert_eq!(format!("{:#}", e), "cvenv run: no env selected");
        assert_eq!(
            e.downcast_ref::<Hinted>().map(|h| h.hint.as_str()),
            Some("pass --env NAME")
        );
        let plain = anyhow::anyhow!("boom");
        assert!(plain.downcast_ref::<Hinted>().is_none());
    }
}
