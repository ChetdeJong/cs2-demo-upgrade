use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, ValueEnum};
use cs2_demo_upgrade_core::convert::Progress;
use cs2_demo_upgrade_core::convert::port_14089::{self, AnimationFrames};
use cs2_demo_upgrade_core::demo::packet::field;
use cs2_demo_upgrade_core::demo::{self, Demo, cmd, pb, verify};
use memmap2::Mmap;
use std::fs::{self, File};
use std::io::BufWriter;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Instant;

const VERSION: &str = concat!(
	env!("CARGO_PKG_VERSION"),
	"\n\nCopyright (C) 2026 ChetdeJong\n",
	"License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>\n",
	"This is free software: you are free to change and redistribute it.\n",
	"There is NO WARRANTY, to the extent permitted by law."
);

const SUPPORTED_PATCHES: RangeInclusive<i32> = 13948..=14088;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Target {
	#[value(name = "14089")]
	V14089,
}

impl Target {
	fn suffix(self) -> &'static str {
		match self {
			Self::V14089 => "14089",
		}
	}

	fn patch(self) -> u32 {
		match self {
			Self::V14089 => port_14089::TARGET_PATCH,
		}
	}
}

#[derive(Debug, Parser)]
#[command(name = "cs2-demo-upgrade", version = VERSION, about = "Upgrade older CS2 demos to 1.41.5.5")]
struct Cli {
	#[arg(value_name = "DEMO")]
	demo: Option<PathBuf>,

	/// defaults to <stem>_<target>.dem alongside input
	#[arg(short = 'o', long = "output", value_name = "OUT")]
	output: Option<PathBuf>,

	#[arg(long, value_enum)]
	target: Option<Target>,

	#[arg(long, value_name = "DEMO")]
	verify: Option<PathBuf>,

	#[arg(short = 'v', long)]
	verbose: bool,
}

struct PortOutcome {
	bytes_out: u64,
	verbose_lines: Vec<String>,
	warnings: Vec<String>,
}

fn map_file(path: &Path) -> Result<Mmap> {
	let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
	// SAFETY: read-only mapping; this tool never mutates its input file.
	unsafe { Mmap::map(&file) }.with_context(|| format!("map {}", path.display()))
}

fn read_patch_version(demo: &Demo<'_>) -> Result<i32> {
	let header = demo
		.first(cmd::FILE_HEADER)
		.context("demo has no DEM_FileHeader")?
		.data()?;
	Ok(pb::get_varint(&header, field::FILE_HEADER_PATCH_VERSION)?.map_or(0, pb::int32))
}

fn default_output_path(input: &Path, suffix: &str) -> PathBuf {
	let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
	let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("dem");
	input.with_file_name(format!("{stem}_{suffix}.{ext}"))
}

fn ensure_distinct_output(input: &Path, out_path: &Path) -> Result<()> {
	if out_path.exists() {
		let in_canon = fs::canonicalize(input).with_context(|| format!("resolve {}", input.display()))?;
		let out_canon = fs::canonicalize(out_path).with_context(|| format!("resolve {}", out_path.display()))?;
		if in_canon == out_canon {
			bail!("output path matches input file: {}", out_path.display());
		}
	}
	Ok(())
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

fn run_port_14089(
	demo: &Demo<'_>,
	writer: BufWriter<File>,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<PortOutcome> {
	let (writer, report) = port_14089::run(demo, writer, AnimationFrames::Kept, on_progress)?;
	drop(writer);

	let removed_entities: u64 = report.entities_removed.values().sum();
	let dropped_fields: u64 = report.fields_dropped.values().sum();
	let states_written: u64 = report.states_written.values().sum();
	let verbose_lines = vec![
		format!(
			"frames {}, fields copied {}, requantised {}, dropped {}, models remapped {}, manifest +{}",
			report.frames,
			report.fields_copied,
			report.fields_requantised,
			dropped_fields,
			report.models_remapped,
			report.manifest_added
		),
		format!(
			"removed: {} entities, {} baselines, {} animation frames; weapon states written: {}",
			removed_entities, report.baselines_removed, report.animation_frames_removed, states_written
		),
	];
	let mut warnings = Vec::new();
	if report.unknown_pawn_models > 0 {
		warnings.push(format!(
			"{} pawn entries had unknown models",
			report.unknown_pawn_models
		));
	}

	Ok(PortOutcome {
		bytes_out: report.bytes_out,
		verbose_lines,
		warnings,
	})
}

fn run_port(
	target: Target,
	demo: &Demo<'_>,
	writer: BufWriter<File>,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<PortOutcome> {
	match target {
		Target::V14089 => run_port_14089(demo, writer, on_progress),
	}
}

fn check_port_output(target: Target, src: &Demo<'_>, written: &Demo<'_>) -> Result<()> {
	match target {
		Target::V14089 => port_14089::check_output(src, written),
	}
}

fn run_upgrade(
	input: &Path,
	input_bytes: u64,
	demo: &Demo<'_>,
	patch_from: i32,
	out_path: &Path,
	target: Target,
	verbose: bool,
) -> Result<()> {
	let total_start = Instant::now();
	let out_file = File::create(out_path).with_context(|| format!("create {}", out_path.display()))?;
	let writer = BufWriter::new(out_file);

	let mut on_progress = |p: Progress| {
		eprint!("\r{}: {}/{} frames", p.stage, p.done, p.total);
		if p.done == p.total {
			eprintln!();
		}
	};

	println!("{}", input.display());
	let outcome = run_port(target, demo, writer, &mut on_progress)?;
	let convert_elapsed = total_start.elapsed();

	// TODO: make verify disabled by default when all ports are done to save up time
	let verify_start = Instant::now();
	let written_map = map_file(out_path)?;
	let written_demo = Demo::parse(&written_map).with_context(|| format!("parse {}", out_path.display()))?;
	check_port_output(target, demo, &written_demo)?;
	let verify_report = verify::run(&written_demo);
	if !verify_report.ok() {
		bail!(
			"output failed structural verification: {}",
			verify_report.errors.join("; ")
		);
	}
	let verify_elapsed = verify_start.elapsed();
	let total_elapsed = total_start.elapsed();

	println!("Converted: {}", out_path.display());
	println!(
		"Patch {} -> {}; Size {:.2} -> {:.2} MiB",
		demo::format_patch(patch_from),
		demo::format_patch(target.patch() as i32),
		input_bytes as f64 / (1024.0 * 1024.0),
		outcome.bytes_out as f64 / (1024.0 * 1024.0)
	);
	println!("Time total: {:.2}s", total_elapsed.as_secs_f64());

	if verbose {
		for line in &outcome.verbose_lines {
			println!("{line}");
		}
		println!(
			"timing: convert {:.2}s, verify {:.2}s",
			convert_elapsed.as_secs_f64(),
			verify_elapsed.as_secs_f64()
		);
	}
	for warning in &outcome.warnings {
		println!("warning: {warning}");
	}
	Ok(())
}

fn main() -> Result<()> {
	let cli = Cli::parse();

	if let Some(verify_path) = cli.verify {
		return run_verify(&verify_path);
	}

	let Some(demo_path) = cli.demo else {
		bail!("no demo specified; pass <DEMO> --target 14089 or --verify <DEMO>");
	};
	let Some(target) = cli.target else {
		bail!("--target 14089 is currently required during phased build");
	};

	let map = map_file(&demo_path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", demo_path.display()))?;
	let patch_from = read_patch_version(&demo)?;
	ensure!(
		SUPPORTED_PATCHES.contains(&patch_from),
		"unsupported demo patch {}: supported range is {}..={}",
		demo::format_patch(patch_from),
		demo::format_patch(*SUPPORTED_PATCHES.start()),
		demo::format_patch(*SUPPORTED_PATCHES.end())
	);

	let out_path = cli
		.output
		.unwrap_or_else(|| default_output_path(&demo_path, target.suffix())); // TODO: change to upgraded later
	ensure_distinct_output(&demo_path, &out_path)?;

	run_upgrade(
		&demo_path,
		map.len() as u64,
		&demo,
		patch_from,
		&out_path,
		target,
		cli.verbose,
	)
}
