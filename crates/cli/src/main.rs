mod io_ops;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use cs2_demo_upgrade_core::convert::{self, Progress, UpgradeReport, Verify, port_14089, port_14130, port_14155};
use cs2_demo_upgrade_core::demo::{self, Demo, verify};
use io_ops::{
	OverwriteChoice, PartialFile, collect_batch_jobs, confirm_batch, confirm_single_overwrite, default_output_path,
	ensure_distinct_output, map_file, pause_if_standalone_console,
};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

const VERSION: &str = concat!(
	env!("CARGO_PKG_VERSION"),
	"\n\nCopyright (C) 2026 ChetdeJong\n",
	"License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>\n",
	"This is free software: you are free to change and redistribute it.\n",
	"There is NO WARRANTY, to the extent permitted by law."
);

#[derive(Debug, Parser)]
#[command(
	name = "cs2-demo-upgrade",
	version = VERSION,
	about = "Upgrade older CS2 demos to 1.41.5.5",
	args_conflicts_with_subcommands = true
)]
struct Cli {
	#[command(subcommand)]
	command: Option<Command>,

	/// Demo file or folder containing demos
	#[arg(value_name = "DEMO_OR_DIR")]
	input: Option<PathBuf>,

	/// Output file (for a single demo) or output folder (for a folder input)
	#[arg(short = 'o', long = "output", value_name = "OUT")]
	output: Option<PathBuf>,

	/// Include subfolders when input is a folder
	#[arg(short = 'r', long)]
	recursive: bool,

	/// Overwrite existing output files and skip confirmation prompts
	#[arg(long)]
	force: bool,

	/// Check output during and after conversion (slower)
	#[arg(long)]
	verify: bool,

	#[arg(short = 'v', long)]
	verbose: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
	/// Structurally check an existing demo without converting it
	Verify {
		#[arg(value_name = "DEMO")]
		demo: PathBuf,
	},
}

fn run_verify(path: &Path) -> Result<()> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;
	let report = verify::run(&demo);
	println!(
		"frames {}, packets {}, net messages {}",
		report.frames, report.packets, report.messages
	);
	let fmt_opt = |v: Option<i32>| v.map_or_else(|| "none".to_string(), demo::format_patch);
	println!(
		"protocol: header {}, ServerInfo {}",
		fmt_opt(report.header_protocol),
		fmt_opt(report.server_info_protocol)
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

fn format_14089_stats(report: &port_14089::Report) -> (String, Vec<String>) {
	let line = format!(
		"port14089: frames {}, entities removed {}, fields copied {}, requantised {}, dropped {}, models remapped {}",
		report.frames,
		report.entities_removed,
		report.fields_copied,
		report.fields_requantised,
		report.fields_dropped,
		report.models_remapped,
	);
	let mut warnings = Vec::new();
	if report.unknown_pawn_models > 0 {
		warnings.push(format!(
			"{} pawn entries had unknown models",
			report.unknown_pawn_models
		));
	}
	(line, warnings)
}

fn format_14130_stats(report: &port_14130::Report) -> String {
	format!(
		"port14130: frames {}, models replaced {}, models injected {}",
		report.frames, report.models_replaced, report.models_injected
	)
}

fn format_14155_stats(report: &port_14155::Report) -> (String, Vec<String>) {
	let line = format!(
		"port14155: frames {}, entities removed {}, fields copied {}, requantised {}, dropped {}, resources remapped {}, recipes {}, particles {}, mag drops {}, flinches {}",
		report.frames,
		report.entities_removed,
		report.fields_copied,
		report.fields_requantised,
		report.fields_dropped,
		report.resources_remapped,
		report.recipes_emitted,
		report.particles_emitted,
		report.mag_drops_emitted,
		report.flinches_triggered,
	);
	let mut warnings = Vec::new();
	if report.unknown_pawn_models > 0 {
		warnings.push(format!(
			"{} pawn entries had unknown models",
			report.unknown_pawn_models
		));
	}
	if report.hit_bones_unmapped > 0 {
		warnings.push(format!(
			"{} hit-bone writes were outside the 14155 bone map",
			report.hit_bones_unmapped
		));
	}
	(line, warnings)
}

fn collect_report_lines(report: &UpgradeReport) -> (Vec<String>, Vec<String>) {
	let mut verbose_lines = Vec::new();
	let mut warnings = Vec::new();
	if let Some(r) = &report.port_14089 {
		let (line, w) = format_14089_stats(r);
		verbose_lines.push(line);
		warnings.extend(w);
	}
	if let Some(r) = &report.port_14130 {
		verbose_lines.push(format_14130_stats(r));
	}
	let (line, w) = format_14155_stats(&report.port_14155);
	verbose_lines.push(line);
	warnings.extend(w);
	(verbose_lines, warnings)
}

fn convert_one(input_path: &Path, out_path: &Path, verify: Verify, verbose: bool) -> Result<()> {
	let map = map_file(input_path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", input_path.display()))?;

	let total_start = Instant::now();
	let (partial, file) = PartialFile::create(out_path)?;
	let writer = BufWriter::new(file);

	let mut progress_open = false;
	let mut on_progress = |p: Progress| {
		eprint!("\r{}: {}/{} frames", p.stage, p.done, p.total);
		if p.done == p.total {
			eprintln!();
			progress_open = false;
		} else {
			progress_open = true;
		}
	};

	let result = convert::upgrade(&demo, writer, verify, &mut on_progress);
	if progress_open {
		eprintln!();
	}
	let (writer, report) = result?;
	drop(writer);
	let convert_elapsed = total_start.elapsed();

	let verify_elapsed = if verify == Verify::On {
		let verify_start = Instant::now();
		// Drop the mapping before committing so Windows does not reject renaming `.partial`.
		{
			let written_map = map_file(partial.path())?;
			let written_demo =
				Demo::parse(&written_map).with_context(|| format!("parse {}", partial.path().display()))?;
			convert::check_output(&demo, &written_demo)?;
			let verify_report = verify::run(&written_demo);
			if !verify_report.ok() {
				bail!(
					"output failed structural verification: {}",
					verify_report.errors.join("; ")
				);
			}
		}
		Some(verify_start.elapsed())
	} else {
		None
	};

	partial.commit()?;
	let total_elapsed = total_start.elapsed();

	println!("Converted: {}", out_path.display());
	println!(
		"Patch {} -> {}; Size {:.2} -> {:.2} MiB",
		demo::format_patch(report.patch_from),
		demo::format_patch(report.patch_to as i32),
		map.len() as f64 / (1024.0 * 1024.0),
		report.bytes_out as f64 / (1024.0 * 1024.0)
	);
	println!("Time total: {:.2}s", total_elapsed.as_secs_f64());

	let (verbose_lines, warnings) = collect_report_lines(&report);
	if verbose {
		for line in &verbose_lines {
			println!("{line}");
		}
		match verify_elapsed {
			Some(elapsed) => println!(
				"timing: convert {:.2}s, verify {:.2}s",
				convert_elapsed.as_secs_f64(),
				elapsed.as_secs_f64()
			),
			None => println!("timing: convert {:.2}s", convert_elapsed.as_secs_f64()),
		}
	}
	for warning in &warnings {
		println!("warning: {warning}");
	}
	Ok(())
}

fn run_single(input_path: &Path, cli: &Cli) -> Result<()> {
	if cli.recursive {
		bail!("--recursive (-r) only applies when input is a folder");
	}
	let out_path = cli.output.clone().unwrap_or_else(|| default_output_path(input_path));
	if out_path.is_dir() {
		bail!("output path is a directory: {}", out_path.display());
	}
	ensure_distinct_output(input_path, &out_path)?;
	if !confirm_single_overwrite(&out_path, cli.force)? {
		println!("Aborted.");
		return Ok(());
	}

	let verify = if cli.verify { Verify::On } else { Verify::Off };
	println!("{}", input_path.display());
	convert_one(input_path, &out_path, verify, cli.verbose)
}

fn run_batch(input_dir: &Path, cli: &Cli) -> Result<()> {
	let mut jobs = collect_batch_jobs(input_dir, cli.output.as_deref(), cli.recursive)?;
	if jobs.is_empty() {
		println!("No demos found in {}", input_dir.display());
		return Ok(());
	}

	let total_found = jobs.len();
	let existing_count = jobs.iter().filter(|j| j.output.exists()).count();
	println!(
		"Found {total_found} demo(s) in {}{}",
		input_dir.display(),
		if cli.recursive { " (recursive)" } else { "" }
	);

	let mut skipped = 0usize;
	match confirm_batch(total_found, existing_count, cli.force)? {
		OverwriteChoice::OverwriteAll => {}
		OverwriteChoice::SkipExisting => {
			jobs.retain(|j| {
				if j.output.exists() {
					skipped += 1;
					false
				} else {
					true
				}
			});
			if jobs.is_empty() {
				println!("All {skipped} output file(s) already exist; nothing to convert.");
				return Ok(());
			}
		}
		OverwriteChoice::Abort => {
			println!("Aborted.");
			return Ok(());
		}
	}

	let verify = if cli.verify { Verify::On } else { Verify::Off };
	let batch_start = Instant::now();
	let to_run = jobs.len();
	let mut succeeded = 0usize;
	let mut failed = 0usize;

	for (i, job) in jobs.iter().enumerate() {
		println!("[{}/{}] {}", i + 1, to_run, job.input.display());
		match convert_one(&job.input, &job.output, verify, cli.verbose) {
			Ok(()) => succeeded += 1,
			Err(err) => {
				eprintln!("error: {}: {err:#}", job.input.display());
				failed += 1;
			}
		}
	}

	println!(
		"Batch done in {:.2}s: {succeeded} converted, {skipped} skipped, {failed} failed",
		batch_start.elapsed().as_secs_f64()
	);
	if failed > 0 {
		bail!("{failed} of {to_run} demo(s) failed");
	}
	Ok(())
}

fn run() -> Result<()> {
	let cli = Cli::parse();

	if let Some(Command::Verify { demo }) = cli.command {
		return run_verify(&demo);
	}

	let Some(input_path) = cli.input.clone() else {
		bail!("no demo or folder specified; pass <DEMO_OR_DIR> or `verify <DEMO>`");
	};
	if !input_path.exists() {
		bail!("input path does not exist: {}", input_path.display());
	}

	if input_path.is_dir() {
		run_batch(&input_path, &cli)
	} else {
		run_single(&input_path, &cli)
	}
}

fn main() -> ExitCode {
	let code = match run() {
		Ok(()) => ExitCode::SUCCESS,
		Err(err) => {
			eprintln!("Error: {err:?}");
			ExitCode::FAILURE
		}
	};
	pause_if_standalone_console();
	code
}
