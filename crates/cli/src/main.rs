use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use cs2_demo_upgrade_core::convert::port_14089::{self, AnimationFrames};
use cs2_demo_upgrade_core::convert::port_14130;
use cs2_demo_upgrade_core::convert::port_14155;
use cs2_demo_upgrade_core::convert::{Progress, Verify};
use cs2_demo_upgrade_core::demo::{self, Demo, verify};
use memmap2::Mmap;
use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Seek, Write};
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

const SUPPORTED_PATCHES: RangeInclusive<i32> = port_14089::SOURCE_FIRST..=port_14155::SOURCE_LAST;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Target {
	#[value(name = "14089")]
	V14089,
	#[value(name = "14130")]
	V14130,
	#[value(name = "14155")]
	V14155,
}

impl Target {
	fn suffix(self) -> &'static str {
		match self {
			Self::V14089 => "14089",
			Self::V14130 => "14130",
			Self::V14155 => "14155",
		}
	}

	fn patch(self) -> u32 {
		match self {
			Self::V14089 => port_14089::TARGET_PATCH,
			Self::V14130 => port_14130::TARGET_PATCH,
			Self::V14155 => port_14155::TARGET_PATCH,
		}
	}

	/// Last source patch this target's own port step accepts.
	fn source_last(self) -> i32 {
		match self {
			Self::V14089 => port_14089::SOURCE_LAST,
			Self::V14130 => port_14130::SOURCE_LAST,
			Self::V14155 => port_14155::SOURCE_LAST,
		}
	}

	/// Port steps from `patch_from` up to and including `self`, in order.
	fn chain(self, patch_from: i32) -> Vec<Self> {
		[Self::V14089, Self::V14130, Self::V14155]
			.into_iter()
			.filter(|step| patch_from <= step.source_last() && step.patch() <= self.patch())
			.collect()
	}

	/// Runs this target's port step, appending its stats to `outcome`.
	fn run<W: Write + Seek>(
		self,
		src: &Demo<'_>,
		out: W,
		final_target: Self,
		verify: Verify,
		outcome: &mut PortOutcome,
		on_progress: &mut dyn FnMut(Progress),
	) -> Result<W> {
		let (out, bytes_out, (lines, warnings)) = match self {
			Self::V14089 => {
				// 14155 cannot play back the native animation frames 14089/14130 keep.
				let frames = if final_target == Self::V14155 {
					AnimationFrames::Dropped
				} else {
					AnimationFrames::Kept
				};
				let (out, report) = port_14089::run(src, out, frames, verify, on_progress)?;
				(out, report.bytes_out, format_14089_stats(&report))
			}
			Self::V14130 => {
				let (out, report) = port_14130::run(src, out, on_progress)?;
				(out, report.bytes_out, (vec![format_14130_stats(&report)], Vec::new()))
			}
			Self::V14155 => {
				let (out, report) = port_14155::run(src, out, verify, on_progress)?;
				(out, report.bytes_out, format_14155_stats(&report))
			}
		};
		outcome.bytes_out = bytes_out;
		outcome.verbose_lines.extend(lines);
		outcome.warnings.extend(warnings);
		Ok(out)
	}

	fn check_output(self, src: &Demo<'_>, out: &Demo<'_>) -> Result<()> {
		match self {
			Self::V14089 => port_14089::check_output(src, out),
			Self::V14130 => port_14130::check_output(src, out),
			Self::V14155 => port_14155::check_output(src, out),
		}
	}

	fn source_patches(self) -> RangeInclusive<i32> {
		match self {
			Self::V14089 => port_14089::SOURCE_FIRST..=port_14089::SOURCE_LAST,
			Self::V14130 => port_14089::SOURCE_FIRST..=port_14130::SOURCE_LAST,
			Self::V14155 => port_14089::SOURCE_FIRST..=port_14155::SOURCE_LAST,
		}
	}
}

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

	#[arg(value_name = "DEMO")]
	demo: Option<PathBuf>,

	/// defaults to <stem>_<target>.dem alongside input
	#[arg(short = 'o', long = "output", value_name = "OUT")]
	output: Option<PathBuf>,

	#[arg(long, value_enum)]
	target: Option<Target>,

	/// check output during and after conversion (slower)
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

#[derive(Default)]
struct PortOutcome {
	bytes_out: u64,
	verbose_lines: Vec<String>,
	warnings: Vec<String>,
	/// Intermediate step outputs, kept only with `--verify` for post-write checks.
	intermediates: Vec<Vec<u8>>,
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
	let verbose_lines = vec![format!(
		"port14089: frames {}, entities removed {}, fields copied {}, requantised {}, dropped {}, models remapped {}",
		report.frames,
		report.entities_removed,
		report.fields_copied,
		report.fields_requantised,
		report.fields_dropped,
		report.models_remapped,
	)];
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

fn format_14155_stats(report: &port_14155::Report) -> (Vec<String>, Vec<String>) {
	let verbose_lines = vec![format!(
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
	)];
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
	(verbose_lines, warnings)
}

fn run_port(
	target: Target,
	demo: &Demo<'_>,
	patch_from: i32,
	verify: Verify,
	writer: BufWriter<File>,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<PortOutcome> {
	let chain = target.chain(patch_from);
	let (&last, steps) = chain.split_last().context("no port steps for demo")?;
	let mut outcome = PortOutcome::default();
	let mut intermediates: Vec<Vec<u8>> = Vec::new();
	for &step in steps {
		let bytes = {
			let parsed;
			let src = match intermediates.last() {
				Some(bytes) => {
					parsed = Demo::parse(bytes).context("parse intermediate demo")?;
					&parsed
				}
				None => demo,
			};
			step.run(src, Cursor::new(Vec::new()), target, verify, &mut outcome, on_progress)?
				.into_inner()
		};
		if verify == Verify::Off {
			intermediates.clear();
		}
		intermediates.push(bytes);
	}

	let parsed;
	let src = match intermediates.last() {
		Some(bytes) => {
			parsed = Demo::parse(bytes).context("parse intermediate demo")?;
			&parsed
		}
		None => demo,
	};
	drop(last.run(src, writer, target, verify, &mut outcome, on_progress)?);
	if verify == Verify::On {
		outcome.intermediates = intermediates;
	}
	Ok(outcome)
}

/// Checks each chained step against its own input and output.
fn check_port_output(chain: &[Target], src: &Demo<'_>, intermediates: &[Vec<u8>], written: &Demo<'_>) -> Result<()> {
	let parsed = intermediates
		.iter()
		.map(|bytes| Demo::parse(bytes).context("parse intermediate demo"))
		.collect::<Result<Vec<_>>>()?;
	let inputs = std::iter::once(src).chain(&parsed);
	let outputs = parsed.iter().chain(std::iter::once(written));
	for ((step, input), output) in chain.iter().zip(inputs).zip(outputs) {
		step.check_output(input, output)?;
	}
	Ok(())
}

fn run_upgrade(
	input_bytes: u64,
	demo: &Demo<'_>,
	patch_from: i32,
	out_path: &Path,
	target: Target,
	verify: Verify,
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

	let outcome = run_port(target, demo, patch_from, verify, writer, &mut on_progress)?;
	let convert_elapsed = total_start.elapsed();

	let verify_elapsed = if verify == Verify::On {
		let verify_start = Instant::now();
		let written_map = map_file(out_path)?;
		let written_demo = Demo::parse(&written_map).with_context(|| format!("parse {}", out_path.display()))?;
		check_port_output(&target.chain(patch_from), demo, &outcome.intermediates, &written_demo)?;
		let verify_report = verify::run(&written_demo);
		if !verify_report.ok() {
			bail!(
				"output failed structural verification: {}",
				verify_report.errors.join("; ")
			);
		}
		Some(verify_start.elapsed())
	} else {
		None
	};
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
		match verify_elapsed {
			Some(elapsed) => println!(
				"timing: convert {:.2}s, verify {:.2}s",
				convert_elapsed.as_secs_f64(),
				elapsed.as_secs_f64()
			),
			None => println!("timing: convert {:.2}s", convert_elapsed.as_secs_f64()),
		}
	}
	for warning in &outcome.warnings {
		println!("warning: {warning}");
	}
	Ok(())
}

fn main() -> Result<()> {
	let cli = Cli::parse();

	if let Some(Command::Verify { demo }) = cli.command {
		return run_verify(&demo);
	}

	let Some(demo_path) = cli.demo else {
		bail!("no demo specified; pass <DEMO> --target 14089|14130|14155 or `verify <DEMO>`");
	};
	let Some(target) = cli.target else {
		bail!("--target 14089|14130|14155 is currently required during phased build");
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

	println!("{}", demo_path.display());
	run_upgrade(
		map.len() as u64,
		&demo,
		patch_from,
		&out_path,
		target,
		if cli.verify { Verify::On } else { Verify::Off },
		cli.verbose,
	)
}
