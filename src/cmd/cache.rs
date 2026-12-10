//! `cvenv cache`: the package cache of builds (see `crate::cache`).

use crate::cache;
use anyhow::Result;

#[derive(clap::Subcommand)]
pub(crate) enum CacheAction {
    /// Print the package cache's directory
    Dir,
    /// Print how much space the package cache takes
    Size,
    /// Remove packages and repodata no build has used for a while
    Prune {
        /// Remove what is unused for this many days (default: `cache-retention`, 30)
        #[arg(long)]
        days: Option<u64>,
        /// Don't wait for builds using the cache to finish (they may then fail)
        #[arg(long)]
        force: bool,
    },
    /// Remove everything from the package cache
    Clean {
        /// Don't wait for builds using the cache to finish (they may then fail)
        #[arg(long)]
        force: bool,
    },
}

pub(crate) fn cmd_cache(action: CacheAction) -> Result<()> {
    match action {
        CacheAction::Dir => println!("{}", cache::dir().display()),
        CacheAction::Size => {
            println!("{}", crate::util::human_size(cache::size_of(&cache::dir())))
        }
        CacheAction::Prune { days, force } => cache::cmd_prune(days, force)?,
        CacheAction::Clean { force } => cache::cmd_clean(force)?,
    }
    Ok(())
}
