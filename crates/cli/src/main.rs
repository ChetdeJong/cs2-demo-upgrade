use anyhow::{Context, Result, bail};
use clap::Parser;
use cs2_demo_upgrade_core::demo::{Demo, verify};
use memmap2::Mmap;
use std::fs::File;
use std::path::{Path, PathBuf};

const VERSION: &str = concat!(
	env!("CARGO_PKG_VERSION"),
	"\n\nCopyright (C) 2026 ChetdeJong\n",
	"License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>\n",
	"This is free software: you are free to change and redistribute it.\n",
	"There is NO WARRANTY, to the extent permitted by law."
);

#[derive(Debug, Parser)]
#[command(name = "cs2-demo-upgrade", version = VERSION, about = "Upgrade older CS2 demos to 1.41.5.5")]
struct Cli {
	#[arg(long, value_name = "DEMO")]
	verify: Option<PathBuf>,
}

fn map_file(path: &Path) -> Result<Mmap> {
	let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
	// SAFETY: read-only mapping; this tool never mutates its input file.
	unsafe { Mmap::map(&file) }.with_context(|| format!("map {}", path.display()))
}

fn run_verify(path: &Path) -> Result<()> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;
	let report = verify::run(&demo);
	println!(
		"frames {}, packets {}, net messages {}",
		report.frames, report.packets, report.messages
	);
	println!(
		"protocol: header {:?}, ServerInfo {:?}",
		report.header_protocol, report.server_info_protocol
	);
	for warning in &report.warnings {
		println!("warning: {warning}");
	}
	for error in &report.errors {
		println!("error: {error}");
	}
	if !report.ok() {
		bail!("{} verification error(s)", report.errors.len());
	}
	println!("OK");
	Ok(())
}

fn main() -> Result<()> {
	let cli = Cli::parse();
	let Some(demo_path) = cli.verify else {
		bail!("no demo specified; pass --verify <DEMO>");
	};
	run_verify(&demo_path)
}
