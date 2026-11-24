use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::{Parser, Subcommand};
use cs2_demo_upgrade_core::codec::Schema;
use cs2_demo_upgrade_core::demo::packet::{self, field, msg};
use cs2_demo_upgrade_core::demo::{self, Demo, cmd, pb};
use memmap2::Mmap;
use serde::Serialize;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const TARGET_14089: u32 = 14089;

#[derive(Debug, Parser)]
#[command(name = "extract-ref", about = "Extract demo-derived reference snapshots into data/")]
struct Cli {
	#[command(subcommand)]
	command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
	#[command(name = "14089")]
	Ref14089 {
		/// multiple inputs are verified for invariance
		#[arg(required = true, value_name = "DEMO")]
		demos: Vec<PathBuf>,
		#[arg(short, long, default_value = "data/14089_reference.json")]
		output: PathBuf,
	},
}

#[derive(Debug, PartialEq, Eq)]
struct Extracted14089 {
	patch_version: u32,
	build_num: u32,
	max_classes: u32,
	send_tables: Vec<u8>,
	class_info: Vec<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Reference14089Json {
	patch_version: u32,
	build_num: u32,
	max_classes: u32,
	send_tables: String,
	class_info: String,
}

fn map_file(path: &Path) -> Result<Mmap> {
	let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
	// SAFETY: read-only mapping; this tool never mutates input demos.
	unsafe { Mmap::map(&file) }.with_context(|| format!("map {}", path.display()))
}

fn extract_14089_one(path: &Path) -> Result<Extracted14089> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;

	let header = demo
		.first(cmd::FILE_HEADER)
		.context("demo has no DEM_FileHeader")?
		.data()?;
	let patch_version = pb::get_varint(&header, field::FILE_HEADER_PATCH_VERSION)?
		.map(pb::int32)
		.context("DEM_FileHeader has no patch_version")?;
	ensure!(
		patch_version == TARGET_14089 as i32,
		"expected patch {}, got {}",
		demo::format_patch(TARGET_14089 as i32),
		demo::format_patch(patch_version)
	);
	let build_num = pb::get_varint(&header, field::FILE_HEADER_BUILD_NUM)?
		.map(pb::int32)
		.filter(|&v| v > 0)
		.context("DEM_FileHeader has no build_num")? as u32;

	let mut server_info_protocol = None;
	let mut server_info_max_classes = None;
	for frame in demo.frames.iter().filter(|f| f.cmd == cmd::SIGNON_PACKET) {
		for message in packet::messages(frame)?.messages {
			if message.msg_type == msg::SVC_SERVER_INFO {
				server_info_protocol = pb::get_varint(&message.payload, field::SERVER_INFO_PROTOCOL)?.map(pb::int32);
				server_info_max_classes =
					pb::get_varint(&message.payload, field::SERVER_INFO_MAX_CLASSES)?.map(pb::int32);
				break;
			}
		}
		if server_info_protocol.is_some() {
			break;
		}
	}
	ensure!(
		server_info_protocol == Some(TARGET_14089 as i32),
		"svc_ServerInfo protocol {} does not match {}",
		server_info_protocol.map_or_else(|| "none".to_string(), demo::format_patch),
		demo::format_patch(TARGET_14089 as i32)
	);

	let class_info_frame = demo.first(cmd::CLASS_INFO).context("demo has no DEM_ClassInfo")?;
	let send_tables_frame = demo.frames[..class_info_frame.index]
		.iter()
		.rev()
		.find(|f| f.cmd == cmd::SEND_TABLES)
		.context("no DEM_SendTables before DEM_ClassInfo")?;
	let send_tables = send_tables_frame.data()?.into_owned();
	let class_info = class_info_frame.data()?.into_owned();

	let class_count = pb::get_repeated(&class_info, 1)?.len() as u32;
	let max_classes = server_info_max_classes
		.filter(|&v| v > 0)
		.map(|v| v as u32)
		.unwrap_or(class_count);
	ensure!(
		max_classes == class_count,
		"svc_ServerInfo.max_classes ({max_classes}) != DEM_ClassInfo count ({class_count})"
	);

	let schema = Schema::from_frames(&send_tables, &class_info).context("validate extracted 14089 schema")?;
	ensure!(
		!schema.classes.iter().any(|c| c.name == "CCSGOViewModel"),
		"14089 schema unexpectedly contains CCSGOViewModel"
	);

	Ok(Extracted14089 {
		patch_version: TARGET_14089,
		build_num,
		max_classes,
		send_tables,
		class_info,
	})
}

fn run_14089(demos: &[PathBuf], output: &Path) -> Result<()> {
	let first_path = &demos[0];
	let reference =
		extract_14089_one(first_path).with_context(|| format!("extract reference from {}", first_path.display()))?;

	for other_path in &demos[1..] {
		let candidate = extract_14089_one(other_path)
			.with_context(|| format!("extract reference from {}", other_path.display()))?;
		if candidate.build_num != reference.build_num {
			bail!(
				"build_num mismatch: {} has {}, {} has {}",
				first_path.display(),
				reference.build_num,
				other_path.display(),
				candidate.build_num
			);
		}
		if candidate.max_classes != reference.max_classes {
			bail!(
				"max_classes mismatch: {} has {}, {} has {}",
				first_path.display(),
				reference.max_classes,
				other_path.display(),
				candidate.max_classes
			);
		}
		if candidate.send_tables != reference.send_tables {
			bail!(
				"DEM_SendTables mismatch between {} ({} bytes) and {} ({} bytes)",
				first_path.display(),
				reference.send_tables.len(),
				other_path.display(),
				candidate.send_tables.len()
			);
		}
		if candidate.class_info != reference.class_info {
			bail!(
				"DEM_ClassInfo mismatch between {} ({} bytes) and {} ({} bytes)",
				first_path.display(),
				reference.class_info.len(),
				other_path.display(),
				candidate.class_info.len()
			);
		}
	}

	let json = Reference14089Json {
		patch_version: reference.patch_version,
		build_num: reference.build_num,
		max_classes: reference.max_classes,
		send_tables: BASE64.encode(&reference.send_tables),
		class_info: BASE64.encode(&reference.class_info),
	};
	let mut serialized = serde_json::to_string_pretty(&json)?;
	serialized.push('\n');

	if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
		fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
	}
	fs::write(output, &serialized).with_context(|| format!("write {}", output.display()))?;

	println!(
		"wrote {} ({} demo(s) verified invariant: patch {}, build {}, max_classes {}, send_tables {} bytes, class_info {} bytes)",
		output.display(),
		demos.len(),
		demo::format_patch(reference.patch_version as i32),
		reference.build_num,
		reference.max_classes,
		reference.send_tables.len(),
		reference.class_info.len(),
	);
	Ok(())
}

fn main() -> Result<()> {
	let cli = Cli::parse();
	match cli.command {
		Command::Ref14089 { demos, output } => run_14089(&demos, &output),
	}
}
