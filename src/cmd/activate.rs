//! `cvenv activate` and `cvenv deactivate`.

use crate::env::{resolve_env, warn_if_stale};
use crate::runtime;
use crate::util::{die_hint, info, stdout_is_file, stdout_is_tty};
use anyhow::Result;

pub(crate) fn cmd_activate(name: Option<&str>) -> Result<()> {
    let e = resolve_env(name, crate::env::Fallback::DirectoryOnly)?;
    // the shell code must reach a shell: `eval "$(cvenv activate)"` (the shell hook, the
    // activate script) reads it from a pipe. A terminal or a file (`cvenv activate NAME` in a
    // batch script, whose output is the job log) would activate nothing.
    if stdout_is_tty() || stdout_is_file() {
        die_hint(
            "`cvenv activate` must change your current shell",
            &format!(
                "add `eval \"$(cvenv shell-init)\"` to ~/.bashrc; in a script, \
                 `eval \"$(cvenv activate {})\"` or `source {}/activate`",
                e.selector(),
                e.art().display()
            ),
            2,
        );
    }
    if !e.unregistered && e.is_owner() {
        // keep the shim link pointing at this cvenv binary (best effort; never in someone
        // else's env: it would point their shims at our binary)
        let _ = runtime::write_shim_link(&e);
        let _ = runtime::write_activate_script(&e);
    }
    print!("{}", runtime::activation_code(&e));
    if e.built() {
        info(&format!("activated '{}'", e.name));
    }
    warn_if_stale(&e);
    Ok(())
}

pub(crate) fn cmd_deactivate() -> Result<()> {
    if stdout_is_tty() || stdout_is_file() {
        die_hint(
            "`cvenv deactivate` must change your current shell",
            "add `eval \"$(cvenv shell-init)\"` to ~/.bashrc; in a script, \
             `eval \"$(cvenv deactivate)\"`",
            2,
        );
    }
    if std::env::var("CVENV_ACTIVE")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        info("no cvenv env is active");
    }
    print!("{}", runtime::deactivation_code());
    Ok(())
}
