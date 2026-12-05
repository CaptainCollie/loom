use std::{
    path::{Path, PathBuf},
    process,
};

use anyhow::Result;
use clap::{Arg, ArgAction, ArgMatches, Command, crate_description, crate_version};

mod editor;
mod file_metadata;
mod files;
mod git;
mod parser;
mod search;
mod settings;
mod syntax;
mod text;
mod theme_archive;
mod tui;
mod viewer;

use parser::parse;

use crate::files::apply_tree;

fn create_structure<P: AsRef<Path>>(base_dir: P, pattern: &str, dry_run: bool) -> Result<()> {
    let nodes = parse(pattern)?;

    apply_tree(base_dir.as_ref(), &nodes, dry_run)?;
    Ok(())
}

async fn run(matches: &ArgMatches) -> Result<()> {
    let dry_run = matches.get_flag("dry-run");
    let directory = matches
        .get_one::<PathBuf>("directory")
        .map_or_else(std::env::current_dir, |path| Ok(path.clone()))?;
    if let Some(pattern) = matches.get_one::<String>("pattern") {
        let directory = directory.canonicalize()?;
        anyhow::ensure!(directory.is_dir(), "--directory must name a directory");
        create_structure(&directory, pattern, dry_run)?;
    } else {
        let mut app = tui::App::new(tui::navigation::resolve_directory(&directory)?)?;
        let mut terminal = ratatui::init();
        let result = app.run(&mut terminal).await;
        ratatui::restore();
        let shutdown = app.shutdown_background().await;
        result?;
        shutdown?;
    }

    Ok(())
}

#[tokio::main]
async fn main() {
    let matches = Command::new("loom")
        .version(crate_version!())
        .about(crate_description!())
        .arg(
            Arg::new("pattern").help("Structure pattern, e.g. 'dir/{file1, file2, dir 2/{file3}}'"),
        )
        .arg(
            Arg::new("directory")
                .short('C')
                .long("directory")
                .value_parser(clap::value_parser!(PathBuf))
                .help("Open this directory, or create the structure inside it"),
        )
        .arg(
            Arg::new("dry-run")
                .requires("pattern")
                .short('d')
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Preview the structure without creating files"),
        )
        .get_matches();

    if let Err(e) = run(&matches).await {
        eprintln!("Error: {:#}", e);
        process::exit(1);
    }
}
