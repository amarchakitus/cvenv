//! `cvenv activate` and `cvenv deactivate`.

use crate::env::{resolve_env, warn_if_stale};
use crate::runtime;
use crate::util::{die, info, stdout_is_tty};
use anyhow::Result;

pub(crate) fn cmd_activate(name: Option<&str>) -> Result<()> {
    let e = resolve_env(name, false, true)?;
    if stdout_is_tty() {
        die(
            &format!(
                "`cvenv activate` must change your current shell. Either add\n    eval \"$(cvenv shell-init)\"\n\
                 to ~/.bashrc (then `cvenv activate {n}` just works), or run\n    eval \"$(cvenv activate {n})\"   or   source {a}/activate",
                n = e.selector(),
                a = e.art().display()
            ),
            2,
        );
    }
    if !e.unregistered {
        // keep the shim link pointing at this cvenv binary (best effort)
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
    if stdout_is_tty() {
        die(
            "run `eval \"$(cvenv deactivate)\"` or install the shell hook (`cvenv shell-init`)",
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
