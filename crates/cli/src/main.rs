use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, ValueEnum};
use cs2_demo_upgrade_core::convert::Progress;
use cs2_demo_upgrade_core::convert::port_14089::{self, AnimationFrames};
use cs2_demo_upgrade_core::convert::port_14130;
use cs2_demo_upgrade_core::demo::{self, Demo, verify};
use memmap2::Mmap;
use std::fs::{self, File};
use std::io::{BufWriter, Cursor};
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

const SUPPORTED_PATCHES: RangeInclusive<i32> = port_14089::SOURCE_FIRST..=port_14130::SOURCE_LAST;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Target {
	#[value(name = "14089")]
	V14089,
	#[value(name = "14130")]
	V14130,
}

impl Target {
	fn suffix(self) -> &'static str {
		match self {
			Self::V14089 => "14089",
			Self::V14130 => "14130",
		}
	}

	fn patch(self) -> u32 {
		match self {
			Self::V14089 => port_14089::TARGET_PATCH,
			Self::V14130 => port_14130::TARGET_PATCH,
		}
	}

	fn source_patches(self) -> RangeInclusive<i32> {
		match self {
			Self::V14089 => port_14089::SOURCE_FIRST..=port_14089::SOURCE_LAST,
			Self::V14130 => port_14089::SOURCE_FIRST..=port_14130::SOURCE_LAST,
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
	// Intermediate 14089 buffer retained for post-write check when chaining pre-14089 -> 14089 -> 14130.
	intermediate_14089: Option<Vec<u8>>,
}

fn map_file(path: &Path) -> Result<Mmap> {
	let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
	// SAFETY: read-only mapping; this tool never mutates its input file.
	unsafe { Mmap::map(&file) }.with_context(|| format!("map {}", path.display()))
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

fn format_14089_stats(report: &port_14089::Report) -> (Vec<String>, Vec<String>) {
	let removed_entities: u64 = report.entities_removed.values().sum();
	let dropped_fields: u64 = report.fields_dropped.values().sum();
	let states_written: u64 = report.states_written.values().sum();
	let verbose_lines = vec![
		format!(
			"port14089: frames {}, fields copied {}, requantised {}, dropped {}, models remapped {}, manifest +{}",
			report.frames,
			report.fields_copied,
			report.fields_requantised,
			dropped_fields,
			report.models_remapped,
			report.manifest_added
		),
		format!(
			"port14089: removed {} entities, {} baselines, {} animation frames; weapon states written: {}",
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
	(verbose_lines, warnings)
}

fn format_14130_stats(report: &port_14130::Report) -> String {
	format!(
		"port14130: frames {}, models replaced {}, models injected {}",
		report.frames, report.models_replaced, report.models_injected
	)
}

fn run_port_14089(
	demo: &Demo<'_>,
	writer: BufWriter<File>,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<PortOutcome> {
	let (writer, report) = port_14089::run(demo, writer, AnimationFrames::Kept, on_progress)?;
	drop(writer);
	let (verbose_lines, warnings) = format_14089_stats(&report);
	Ok(PortOutcome {
		bytes_out: report.bytes_out,
		verbose_lines,
		warnings,
		intermediate_14089: None,
	})
}

fn run_port_14130(
	demo: &Demo<'_>,
	patch_from: i32,
	writer: BufWriter<File>,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<PortOutcome> {
	if patch_from < port_14130::SOURCE_FIRST {
		let (mid_cursor, report_14089) =
			port_14089::run(demo, Cursor::new(Vec::new()), AnimationFrames::Kept, on_progress)?;
		let mid_bytes = mid_cursor.into_inner();
		let mid_demo = Demo::parse(&mid_bytes).context("parse intermediate 14089 demo")?;
		let (writer, report_14130) = port_14130::run(&mid_demo, writer, on_progress)?;
		drop(writer);

		let (mut verbose_lines, warnings) = format_14089_stats(&report_14089);
		verbose_lines.push(format_14130_stats(&report_14130));
		Ok(PortOutcome {
			bytes_out: report_14130.bytes_out,
			verbose_lines,
			warnings,
			intermediate_14089: Some(mid_bytes),
		})
	} else {
		let (writer, report) = port_14130::run(demo, writer, on_progress)?;
		drop(writer);
		Ok(PortOutcome {
			bytes_out: report.bytes_out,
			verbose_lines: vec![format_14130_stats(&report)],
			warnings: Vec::new(),
			intermediate_14089: None,
		})
	}
}

fn run_port(
	target: Target,
	demo: &Demo<'_>,
	patch_from: i32,
	writer: BufWriter<File>,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<PortOutcome> {
	match target {
		Target::V14089 => run_port_14089(demo, writer, on_progress),
		Target::V14130 => run_port_14130(demo, patch_from, writer, on_progress),
	}
}

fn check_port_output(target: Target, src: &Demo<'_>, outcome: &PortOutcome, written: &Demo<'_>) -> Result<()> {
	match target {
		Target::V14089 => port_14089::check_output(src, written),
		Target::V14130 => match &outcome.intermediate_14089 {
			Some(mid_bytes) => {
				let mid = Demo::parse(mid_bytes).context("parse intermediate 14089 demo")?;
				port_14089::check_output(src, &mid)?;
				port_14130::check_output(&mid, written)
			}
			None => port_14130::check_output(src, written),
		},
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
	let outcome = run_port(target, demo, patch_from, writer, &mut on_progress)?;
	let convert_elapsed = total_start.elapsed();

	// TODO: make verify disabled by default when all ports are done to save up time
	let verify_start = Instant::now();
	let written_map = map_file(out_path)?;
	let written_demo = Demo::parse(&written_map).with_context(|| format!("parse {}", out_path.display()))?;
	check_port_output(target, demo, &outcome, &written_demo)?;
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
		bail!("no demo specified; pass <DEMO> --target 14089|14130 or --verify <DEMO>");
	};
	let Some(target) = cli.target else {
		bail!("--target 14089|14130 is currently required during phased build");
	};

	let map = map_file(&demo_path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", demo_path.display()))?;
	let patch_from = demo::patch_version(&demo)?;
	ensure!(
		SUPPORTED_PATCHES.contains(&patch_from),
		"unsupported demo patch {}: supported range is {}..={}",
		demo::format_patch(patch_from),
		demo::format_patch(*SUPPORTED_PATCHES.start()),
		demo::format_patch(*SUPPORTED_PATCHES.end())
	);
	let target_range = target.source_patches();
	ensure!(
		target_range.contains(&patch_from),
		"demo patch {} is not supported for target {} (supported: {}..={})",
		demo::format_patch(patch_from),
		demo::format_patch(target.patch() as i32),
		demo::format_patch(*target_range.start()),
		demo::format_patch(*target_range.end())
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
