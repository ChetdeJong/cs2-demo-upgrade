use anyhow::{Context, Result, bail};
use memmap2::Mmap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

const UPGRADED_SUFFIX: &str = "_upgraded";

pub(crate) struct BatchJob {
	pub(crate) input: PathBuf,
	pub(crate) output: PathBuf,
}

pub(crate) enum OverwriteChoice {
	OverwriteAll,
	SkipExisting,
	Abort,
}

/// Writes to a sibling `.partial` file and deletes it on drop unless committed.
pub(crate) struct PartialFile {
	partial: PathBuf,
	target: PathBuf,
	committed: bool,
}

impl PartialFile {
	pub(crate) fn create(target: &Path) -> Result<(Self, File)> {
		if let Some(parent) = target.parent()
			&& !parent.as_os_str().is_empty()
		{
			fs::create_dir_all(parent).with_context(|| format!("create directory {}", parent.display()))?;
		}
		let mut partial_os = OsString::from(target.as_os_str());
		partial_os.push(".partial");
		let partial = PathBuf::from(partial_os);
		let file = File::create(&partial).with_context(|| format!("create {}", partial.display()))?;
		Ok((
			Self {
				partial,
				target: target.to_path_buf(),
				committed: false,
			},
			file,
		))
	}

	pub(crate) fn path(&self) -> &Path {
		&self.partial
	}

	pub(crate) fn commit(mut self) -> Result<()> {
		fs::rename(&self.partial, &self.target)
			.with_context(|| format!("rename {} -> {}", self.partial.display(), self.target.display()))?;
		self.committed = true;
		Ok(())
	}
}

impl Drop for PartialFile {
	fn drop(&mut self) {
		if !self.committed {
			let _ = fs::remove_file(&self.partial);
		}
	}
}

pub(crate) fn map_file(path: &Path) -> Result<Mmap> {
	let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
	// SAFETY: read-only mapping; this tool never mutates its input file.
	unsafe { Mmap::map(&file) }.with_context(|| format!("map {}", path.display()))
}

pub(crate) fn default_output_path(input: &Path) -> PathBuf {
	let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
	let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("dem");
	input.with_file_name(format!("{stem}{UPGRADED_SUFFIX}.{ext}"))
}

pub(crate) fn ensure_distinct_output(input: &Path, out_path: &Path) -> Result<()> {
	if out_path.exists() {
		let in_canon = fs::canonicalize(input).with_context(|| format!("resolve {}", input.display()))?;
		let out_canon = fs::canonicalize(out_path).with_context(|| format!("resolve {}", out_path.display()))?;
		if in_canon == out_canon {
			bail!("output path matches input file: {}", out_path.display());
		}
	}
	Ok(())
}

fn is_demo_candidate(path: &Path) -> bool {
	let is_dem = path
		.extension()
		.and_then(|e| e.to_str())
		.is_some_and(|e| e.eq_ignore_ascii_case("dem"));
	if !is_dem {
		return false;
	}
	let already_upgraded = path
		.file_stem()
		.and_then(|s| s.to_str())
		.is_some_and(|s| s.to_ascii_lowercase().ends_with(UPGRADED_SUFFIX));
	!already_upgraded
}

fn collect_demos_in_dir(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
	let mut entries: Vec<_> = fs::read_dir(dir)
		.with_context(|| format!("read directory {}", dir.display()))?
		.collect::<std::io::Result<Vec<_>>>()
		.with_context(|| format!("read directory {}", dir.display()))?;
	entries.sort_by_key(|e| e.file_name());

	for entry in entries {
		let file_type = entry
			.file_type()
			.with_context(|| format!("inspect {}", entry.path().display()))?;
		// Skip symlinks to avoid directory loops.
		if file_type.is_symlink() {
			continue;
		}
		let path = entry.path();
		if file_type.is_dir() {
			if recursive {
				collect_demos_in_dir(&path, true, out)?;
			}
		} else if file_type.is_file() && is_demo_candidate(&path) {
			out.push(path);
		}
	}
	Ok(())
}

pub(crate) fn collect_batch_jobs(
	inputs: &[PathBuf],
	output_dir: Option<&Path>,
	recursive: bool,
) -> Result<Vec<BatchJob>> {
	if let Some(out) = output_dir {
		let looks_like_demo = out.extension().is_some_and(|e| e.eq_ignore_ascii_case("dem"));
		if (out.exists() && !out.is_dir()) || looks_like_demo {
			bail!(
				"output path must be a directory for batch conversion: {}",
				out.display()
			);
		}
	}

	let mut jobs = Vec::new();
	for input in inputs {
		if input.is_dir() {
			let mut dir_inputs = Vec::new();
			collect_demos_in_dir(input, recursive, &mut dir_inputs)?;
			for demo_path in dir_inputs {
				let output = match output_dir {
					Some(out_root) => {
						let rel = demo_path
							.strip_prefix(input)
							.with_context(|| format!("compute relative path for {}", demo_path.display()))?;
						default_output_path(&out_root.join(rel))
					}
					None => default_output_path(&demo_path),
				};
				ensure_distinct_output(&demo_path, &output)?;
				jobs.push(BatchJob {
					input: demo_path,
					output,
				});
			}
		} else {
			let output = match output_dir {
				Some(out_root) => {
					let file_name = input
						.file_name()
						.with_context(|| format!("missing file name: {}", input.display()))?;
					default_output_path(&out_root.join(file_name))
				}
				None => default_output_path(input),
			};
			ensure_distinct_output(input, &output)?;
			jobs.push(BatchJob {
				input: input.clone(),
				output,
			});
		}
	}

	let mut seen_outputs = HashSet::with_capacity(jobs.len());
	for job in &jobs {
		if !seen_outputs.insert(job.output.clone()) {
			bail!("duplicate output path in batch: {}", job.output.display());
		}
	}
	Ok(jobs)
}

fn read_prompt_line(prompt: &str) -> Result<String> {
	eprint!("{prompt}");
	io::stderr().flush()?;
	let mut line = String::new();
	io::stdin().read_line(&mut line)?;
	Ok(line.trim().to_ascii_lowercase())
}

pub(crate) fn confirm_single_overwrite(out_path: &Path, force: bool, non_interactive: bool) -> Result<bool> {
	if !out_path.exists() || force {
		return Ok(true);
	}
	if non_interactive || !io::stdin().is_terminal() {
		bail!(
			"output already exists: {} (pass --force to overwrite)",
			out_path.display()
		);
	}
	let answer = read_prompt_line(&format!("Output exists: {}. Overwrite? [Y/n]: ", out_path.display()))?;
	Ok(matches!(answer.as_str(), "" | "y" | "yes"))
}

pub(crate) fn confirm_batch(
	total: usize,
	existing: usize,
	force: bool,
	non_interactive: bool,
) -> Result<OverwriteChoice> {
	if force {
		return Ok(OverwriteChoice::OverwriteAll);
	}
	if existing > 0 {
		if non_interactive || !io::stdin().is_terminal() {
			bail!("{existing} of {total} output file(s) already exist (pass --force to overwrite)");
		}
		let answer = read_prompt_line(&format!(
			"{existing} of {total} output file(s) already exist. [O]verwrite all / [s]kip existing / [a]bort: "
		))?;
		return Ok(match answer.as_str() {
			"" | "o" | "overwrite" | "overwrite all" | "y" | "yes" => OverwriteChoice::OverwriteAll,
			"s" | "skip" | "skip existing" => OverwriteChoice::SkipExisting,
			_ => OverwriteChoice::Abort,
		});
	}
	if non_interactive || !io::stdin().is_terminal() {
		return Ok(OverwriteChoice::OverwriteAll);
	}
	let answer = read_prompt_line(&format!("Convert {total} demo(s)? [Y/n]: "))?;
	if matches!(answer.as_str(), "" | "y" | "yes") {
		Ok(OverwriteChoice::OverwriteAll)
	} else {
		Ok(OverwriteChoice::Abort)
	}
}

pub(crate) fn pause_if_standalone_console() {
	#[cfg(windows)]
	{
		unsafe extern "system" {
			fn GetConsoleProcessList(process_list: *mut u32, max_count: u32) -> u32;
		}
		let mut pids = [0u32; 2];
		// SAFETY: `pids` holds 2 elements, matching `max_count`.
		let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 2) };
		if count == 1 {
			eprint!("\nPress Enter to exit...");
			let _ = io::stderr().flush();
			let mut line = String::new();
			let _ = io::stdin().read_line(&mut line);
		}
	}
}
