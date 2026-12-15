//! The website's command-line reference (docs/cli.md), generated from cvenv's own help: the
//! commands in the order and groups of `cvenv --help`, each with what `cvenv help COMMAND`
//! prints. A test keeps the file up to date; `CVENV_UPDATE_CLI_DOCS=1` rewrites it.

use crate::cmd::work;
use crate::{Cli, top_help};
use clap::CommandFactory;

const DOC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/cli.md");

/// `cvenv help NAME`, without styling: hand-written for the commands that pass options through
/// to pixi, from clap for the others. None for those with no help of their own.
fn help_of(cli: &clap::Command, name: &str) -> Option<String> {
    Some(match name {
        "add" | "remove" => work::add_remove_help(name),
        "run" | "exec" => work::run_help(name),
        "list" => work::LIST_HELP.to_string(),
        "shell" => work::SHELL_HELP.to_string(),
        _ => cli
            .find_subcommand(name)?
            .clone()
            .render_long_help()
            .to_string(),
    })
}

fn block(help: &str) -> String {
    format!("```text\n{}\n```\n", help.trim_end())
}

fn reference() -> String {
    // (80 columns fit the website's text column)
    let mut cli = Cli::command().term_width(80);
    cli.build(); // usage lines name the full command (`cvenv config set`)
    let mut out = String::from(
        "<!-- Generated from cvenv's help by src/cli_reference.rs: update it with\n     \
         `CVENV_UPDATE_CLI_DOCS=1 pixi run test cli_reference`, not by hand. -->\n\
         # Command line\n\n\
         Every command and its options, as `cvenv help COMMAND` prints them. Commands act on the env\n\
         given by `-n, --env NAME|PATH`, otherwise on the env of the current directory, otherwise on\n\
         the active env.\n",
    );
    for line in top_help().lines().take_while(|l| *l != "Options:") {
        if let Some(group) = line.strip_suffix(':').filter(|l| !l.starts_with(' ')) {
            out.push_str(&format!("\n## {}\n", group));
        } else if let Some(row) = line.strip_prefix("  ") {
            let (name, about) = row.split_once(' ').unwrap_or((row, ""));
            out.push_str(&format!("\n### cvenv {}\n\n", name));
            // (a help text starts with the summary)
            match help_of(&cli, name) {
                Some(help) => out.push_str(&block(&help)),
                None => out.push_str(&format!("{}\n", about.trim())),
            }
            let subs = cli.find_subcommand(name).into_iter().flat_map(|c| {
                c.get_subcommands()
                    .filter(|s| !s.is_hide_set())
                    .collect::<Vec<_>>()
            });
            for sub in subs {
                out.push_str(&format!(
                    "\n#### cvenv {} {}\n\n{}",
                    name,
                    sub.get_name(),
                    block(&sub.clone().render_long_help().to_string())
                ));
            }
        }
    }
    out
}

#[test]
fn cli_reference_is_up_to_date() {
    let want = reference();
    if std::env::var_os("CVENV_UPDATE_CLI_DOCS").is_some() {
        std::fs::write(DOC, &want).unwrap();
        return;
    }
    let have = std::fs::read_to_string(DOC).unwrap_or_default();
    assert!(
        have == want,
        "docs/cli.md is out of date: `CVENV_UPDATE_CLI_DOCS=1 pixi run test cli_reference` updates it"
    );
}
