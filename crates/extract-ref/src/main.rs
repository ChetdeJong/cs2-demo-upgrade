use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::{Parser, Subcommand};
use cs2_demo_upgrade_core::codec::{self, Bits, EntityClasses, Path as FieldPath, Schema, Value};
use cs2_demo_upgrade_core::convert::field_ops;
use cs2_demo_upgrade_core::convert::schema_map::{NamedSchema, SchemaMapper, SchemaRules};
use cs2_demo_upgrade_core::convert::string_tables::{
	self, ANIM_ASSET_DATA_TABLE, ANIM_TASK_TYPES_TABLE, INSTANCE_BASELINE_TABLE,
};
use cs2_demo_upgrade_core::demo::packet::{self, field, msg};
use cs2_demo_upgrade_core::demo::stringtable::{self, TableFormat};
use cs2_demo_upgrade_core::demo::{self, Demo, cmd, pb};
use memmap2::Mmap;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const TARGET_14089: u32 = 14089;
const PREV_ERA_FIRST: i32 = 14130;
const PREV_ERA_LAST: i32 = 14141;
const TARGET_14155: u32 = 14155;

const EXPECTED_ANIM_TASK_TYPES: usize = 16;
const MAX_SAMPLED_PAWNS: usize = 20;
const WORLDMODEL_GRAPH_KEY: &str = "animation/graphs/worldmodel/worldmodel.vnmgraph";
const CHARACTER_SKELETON_KEY: &str = "animation/skeletons/characters/worldmodel.vnmskel";

const PAWN_STATIC_AG2_SUFFIXES: &[&str] = &[
	"m_animationController/m_nAnimationAlgorithm",
	"m_animationController/m_hGraphDefinitionAG2",
	"m_animationController/m_nSerializePoseRecipeVersionAG2",
	"m_animationController/m_nServerGraphInstanceIteration",
	"m_animationController/m_primaryGraphId",
	"m_animationController/m_vecExternalGraphIds",
	"m_animationController/m_vecExternalGraphIds[]",
	"m_animationController/m_vecExternalClipIds",
	"m_animationController/m_vecExternalClipIds[]",
	"m_animationController/m_vecSecondarySkeletonSlotIDs",
	"m_animationController/m_vecSecondarySkeletonSlotIDs[]",
];

const RULES_14141_TO_14155: SchemaRules = SchemaRules {
	renames: &[
		("CEntityIdentity", "m_nameStringableIndex", "m_nameStringTableIndex"),
		("CLightComponent", "m_nIndirectLight", "m_nBounceLight"),
	],
	moves: &[
		(
			"CCSPlayerPawn",
			"m_aimPunchTickBase",
			&["m_pAimPunchServices", "m_predictableBaseTick"],
		),
		(
			"CCSPlayerPawn",
			"m_aimPunchTickFraction",
			&["m_pAimPunchServices", "m_predictableBaseTickInterpAmount"],
		),
		(
			"CCSPlayerPawn",
			"m_aimPunchAngle",
			&["m_pAimPunchServices", "m_predictableBaseAngle"],
		),
		(
			"CCSPlayerPawn",
			"m_aimPunchAngleVel",
			&["m_pAimPunchServices", "m_predictableBaseAngleVel"],
		),
	],
	top_level_copies: &[],
};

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
	#[command(name = "14155")]
	Ref14155 {
		/// at least 2 are required for cross-demo invariance
		#[arg(required = true, value_name = "DEMO")]
		demos: Vec<PathBuf>,
		#[arg(
			long,
			required = true,
			value_name = "DEMO",
			help = "Reference demo from 1.41.3.0 - 1.41.4.1 range"
		)]
		prev_demo: PathBuf,
		#[arg(short, long, default_value = "data/14155_target.json")]
		output: PathBuf,
	},
}

#[derive(Debug, PartialEq, Eq)]
struct ExtractedHeader {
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

#[derive(Debug, PartialEq, Eq)]
struct ExtractedAnimTaskTypes {
	flags: i32,
	fixed_size: bool,
	size_bits: i32,
	varint_bitcounts: bool,
	data_compressed: bool,
	entries: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, PartialEq, Eq)]
struct ExtractedAnimAssetData {
	flags: i32,
	fixed_size: bool,
	size_bits: i32,
	varint_bitcounts: bool,
	data_compressed: bool,
	worldmodel_graph_version: u32,
	worldmodel_graph_resources: Vec<String>,
	character_skeleton_data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExtractedField {
	path: FieldPath,
	name: String,
	bits: Bits,
}

struct Extracted14155 {
	header: ExtractedHeader,
	schema: Schema,
	named: NamedSchema,
	anim_task_types: ExtractedAnimTaskTypes,
	anim_asset_data: ExtractedAnimAssetData,
	pawn_static_ag2: Vec<ExtractedField>,
	baselines: BTreeMap<String, BTreeMap<FieldPath, Bits>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Target14155Json {
	patch_version: u32,
	build_num: u32,
	max_classes: u32,
	send_tables: String,
	class_info: String,
	anim_task_types: AnimTaskTypesJson,
	anim_asset_data: AnimAssetDataJson,
	pawn_static_ag2: Vec<EncodedFieldJson>,
	baseline_defaults: Vec<ClassBaselineDefaultsJson>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AnimTaskTypesJson {
	flags: i32,
	fixed_size: bool,
	size_bits: i32,
	varint_bitcounts: bool,
	data_compressed: bool,
	entries: Vec<StringTableEntryJson>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StringTableEntryJson {
	key: String,
	data: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AnimAssetDataJson {
	flags: i32,
	fixed_size: bool,
	size_bits: i32,
	varint_bitcounts: bool,
	data_compressed: bool,
	worldmodel_graph_key: String,
	worldmodel_graph_version: u32,
	worldmodel_graph_resources: Vec<String>,
	character_skeleton_key: String,
	character_skeleton_data: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EncodedFieldJson {
	path: Vec<i32>,
	name: String,
	bit_len: usize,
	bits: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClassBaselineDefaultsJson {
	class_name: String,
	fields: Vec<EncodedFieldJson>,
}

impl EncodedFieldJson {
	fn from_extracted(field: &ExtractedField) -> Self {
		Self {
			path: field.path.as_slice().to_vec(),
			name: field.name.clone(),
			bit_len: field.bits.len(),
			bits: BASE64.encode(field.bits.bytes()),
		}
	}
}

#[derive(Default)]
struct FoldedStringTable {
	format: Option<TableFormat>,
	data_compressed: bool,
	entries: BTreeMap<i32, stringtable::Entry>,
}

impl FoldedStringTable {
	fn record_create(&mut self, format: TableFormat, data_compressed: bool, entries: Vec<stringtable::Entry>) {
		self.format = Some(format);
		self.data_compressed = data_compressed;
		self.fold_entries(entries);
	}

	fn fold_entries(&mut self, incoming: Vec<stringtable::Entry>) {
		for entry in incoming {
			let old = self.entries.remove(&entry.index);
			let key = entry.key.or_else(|| old.as_ref().and_then(|o| o.key.clone()));
			let value = entry.value.or_else(|| old.and_then(|o| o.value));
			self.entries
				.insert(entry.index, stringtable::Entry { key, value, ..entry });
		}
	}

	fn decoded_items(&self, table_name: &str) -> Result<Vec<(String, Vec<u8>)>> {
		let mut items = Vec::with_capacity(self.entries.len());
		for (&index, entry) in &self.entries {
			let key_bytes = &entry
				.key
				.as_ref()
				.with_context(|| format!("{table_name} entry {index} has no key"))?
				.full;
			let key = String::from_utf8(key_bytes.clone())
				.with_context(|| format!("{table_name} entry {index} key is not valid UTF-8"))?;
			let value = entry
				.value
				.as_ref()
				.map(|v| v.data().map(|d| d.into_owned()))
				.transpose()?
				.unwrap_or_default();
			items.push((key, value));
		}
		Ok(items)
	}
}

fn map_file(path: &Path) -> Result<Mmap> {
	let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
	// SAFETY: read-only mapping; this tool never mutates input demos.
	unsafe { Mmap::map(&file) }.with_context(|| format!("map {}", path.display()))
}

fn write_pretty_json<T: Serialize>(output: &Path, value: &T) -> Result<()> {
	let mut serialized = serde_json::to_string_pretty(value)?;
	serialized.push('\n');
	if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
		fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
	}
	fs::write(output, &serialized).with_context(|| format!("write {}", output.display()))
}

fn extract_header_and_schema(demo: &Demo<'_>, target_patch: u32) -> Result<(ExtractedHeader, Schema)> {
	let header = demo
		.first(cmd::FILE_HEADER)
		.context("demo has no DEM_FileHeader")?
		.data()?;
	let patch_version = pb::get_varint(&header, field::FILE_HEADER_PATCH_VERSION)?
		.map(pb::int32)
		.context("DEM_FileHeader has no patch_version")?;
	ensure!(
		patch_version == target_patch as i32,
		"expected patch {}, got {}",
		demo::format_patch(target_patch as i32),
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
		server_info_protocol == Some(target_patch as i32),
		"svc_ServerInfo protocol {} does not match {}",
		server_info_protocol.map_or_else(|| "none".to_string(), demo::format_patch),
		demo::format_patch(target_patch as i32)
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

	let schema = Schema::from_frames(&send_tables, &class_info)
		.with_context(|| format!("validate extracted {} schema", demo::format_patch(target_patch as i32)))?;

	Ok((
		ExtractedHeader {
			patch_version: target_patch,
			build_num,
			max_classes,
			send_tables,
			class_info,
		},
		schema,
	))
}

fn verify_header_invariance(
	first_path: &Path,
	reference: &ExtractedHeader,
	other_path: &Path,
	candidate: &ExtractedHeader,
) -> Result<()> {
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
	Ok(())
}

fn extract_14089_one(path: &Path) -> Result<ExtractedHeader> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;
	let (header, schema) = extract_header_and_schema(&demo, TARGET_14089)?;
	ensure!(
		!schema.classes.iter().any(|c| c.name == "CCSGOViewModel"),
		"14089 schema unexpectedly contains CCSGOViewModel"
	);
	Ok(header)
}

fn run_14089(demos: &[PathBuf], output: &Path) -> Result<()> {
	let first_path = &demos[0];
	let reference =
		extract_14089_one(first_path).with_context(|| format!("extract reference from {}", first_path.display()))?;

	for other_path in &demos[1..] {
		let candidate = extract_14089_one(other_path)
			.with_context(|| format!("extract reference from {}", other_path.display()))?;
		verify_header_invariance(first_path, &reference, other_path, &candidate)?;
	}

	let json = Reference14089Json {
		patch_version: reference.patch_version,
		build_num: reference.build_num,
		max_classes: reference.max_classes,
		send_tables: BASE64.encode(&reference.send_tables),
		class_info: BASE64.encode(&reference.class_info),
	};
	write_pretty_json(output, &json)?;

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

fn parse_worldmodel_graph(raw: &[u8]) -> Result<(u32, Vec<String>)> {
	ensure!(
		raw.len() >= 8,
		"{WORLDMODEL_GRAPH_KEY} payload too short ({} bytes)",
		raw.len()
	);
	let version = u32::from_le_bytes(raw[0..4].try_into().unwrap());
	let count = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
	// Bound pre-allocation by remaining byte length so corrupt counts cannot over-allocate.
	let mut resources = Vec::with_capacity(count.min(raw.len() - 8));
	let mut cursor = 8;
	for idx in 0..count {
		let nul_offset = raw[cursor..]
			.iter()
			.position(|&b| b == 0)
			.with_context(|| format!("{WORLDMODEL_GRAPH_KEY}: unterminated string {idx}"))?;
		let text = std::str::from_utf8(&raw[cursor..cursor + nul_offset])
			.with_context(|| format!("{WORLDMODEL_GRAPH_KEY}: string {idx} is not valid UTF-8"))?;
		resources.push(text.to_string());
		cursor += nul_offset + 1;
	}
	ensure!(
		cursor == raw.len(),
		"{WORLDMODEL_GRAPH_KEY}: consumed {cursor} of {} bytes",
		raw.len()
	);

	let mut reencoded = Vec::with_capacity(raw.len());
	reencoded.extend_from_slice(&version.to_le_bytes());
	reencoded.extend_from_slice(&(resources.len() as u32).to_le_bytes());
	for resource in &resources {
		reencoded.extend_from_slice(resource.as_bytes());
		reencoded.push(0);
	}
	ensure!(
		reencoded == raw,
		"{WORLDMODEL_GRAPH_KEY}: re-encoded bytes do not match original payload"
	);
	Ok((version, resources))
}

fn is_pawn_static_ag2_field(described_path: &str) -> bool {
	PAWN_STATIC_AG2_SUFFIXES
		.iter()
		.any(|suffix| described_path.ends_with(suffix))
}

fn apply_baseline_entries(
	schema: &Schema,
	index_keys: &mut BTreeMap<i32, Vec<u8>>,
	baselines_by_id: &mut BTreeMap<u32, BTreeMap<FieldPath, Bits>>,
	entries: Vec<stringtable::Entry>,
) -> Result<()> {
	for entry in entries {
		if let Some(key) = entry.key {
			index_keys.insert(entry.index, key.full);
		}
		let (Some(key_bytes), Some(value)) = (index_keys.get(&entry.index), entry.value) else {
			continue;
		};
		let (class_id, suffix) = string_tables::parse_baseline_key(key_bytes)?;
		if suffix.is_some() {
			continue;
		}
		let data = value.data()?;
		let (fields, _) = codec::decode_fields(schema, class_id, &data)
			.with_context(|| format!("decode baseline of {}", schema.class_name(class_id)))?;
		baselines_by_id.insert(class_id, fields.into_iter().map(|f| (f.path, f.value)).collect());
	}
	Ok(())
}

fn extract_14155_one(path: &Path) -> Result<Extracted14155> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;
	let (header, schema) = extract_header_and_schema(&demo, TARGET_14155)?;
	let named = NamedSchema::from_schema(&schema)?;

	let pawn_class_id = named
		.class_id("CCSPlayerPawn")
		.context("14155 schema has no CCSPlayerPawn class")?;
	let secondary_slots_path = named
		.find_path(
			pawn_class_id,
			&["CBodyComponent", "m_animationController/m_vecSecondarySkeletonSlotIDs"],
		)
		.context("CCSPlayerPawn missing CBodyComponent.m_animationController/m_vecSecondarySkeletonSlotIDs")?;

	let mut active_tables: Vec<TableFormat> = Vec::new();
	let mut anim_task_types_table = FoldedStringTable::default();
	let mut anim_asset_data_table = FoldedStringTable::default();
	let mut baseline_index_keys: BTreeMap<i32, Vec<u8>> = BTreeMap::new();
	let mut baselines_by_id: BTreeMap<u32, BTreeMap<FieldPath, Bits>> = BTreeMap::new();

	let mut entity_classes = EntityClasses::default();
	let mut sampled_pawns = 0usize;
	let mut pawn_static_ag2: Option<Vec<ExtractedField>> = None;

	for frame in demo
		.frames
		.iter()
		.filter(|f| matches!(f.cmd, cmd::SIGNON_PACKET | cmd::PACKET))
	{
		for message in packet::messages(frame)?.messages {
			match message.msg_type {
				msg::SVC_CLEAR_ALL_STRING_TABLES => {
					active_tables.clear();
					baseline_index_keys.clear();
				}
				msg::SVC_CREATE_STRING_TABLE => {
					let format = string_tables::parse_table_format(&message.payload)?;
					let (data, count, compressed) = string_tables::decode_create_data(&message.payload)?;
					let entries = stringtable::decode(&data, count, &format)?.entries;
					match format.name.as_str() {
						ANIM_TASK_TYPES_TABLE => {
							anim_task_types_table.record_create(format.clone(), compressed, entries);
						}
						ANIM_ASSET_DATA_TABLE => {
							anim_asset_data_table.record_create(format.clone(), compressed, entries);
						}
						INSTANCE_BASELINE_TABLE => {
							baseline_index_keys.clear();
							apply_baseline_entries(&schema, &mut baseline_index_keys, &mut baselines_by_id, entries)?;
						}
						_ => {}
					}
					active_tables.push(format);
				}
				msg::SVC_UPDATE_STRING_TABLE => {
					let (table_id, data, count) = string_tables::decode_update_data(&message.payload)?;
					let format = usize::try_from(table_id)
						.ok()
						.and_then(|id| active_tables.get(id))
						.context("update of unknown string table")?
						.clone();
					match format.name.as_str() {
						ANIM_TASK_TYPES_TABLE => {
							let entries = stringtable::decode(data, count, &format)?.entries;
							anim_task_types_table.fold_entries(entries);
						}
						ANIM_ASSET_DATA_TABLE => {
							let entries = stringtable::decode(data, count, &format)?.entries;
							anim_asset_data_table.fold_entries(entries);
						}
						INSTANCE_BASELINE_TABLE => {
							let entries = stringtable::decode(data, count, &format)?.entries;
							apply_baseline_entries(&schema, &mut baseline_index_keys, &mut baselines_by_id, entries)?;
						}
						_ => {}
					}
				}
				msg::SVC_PACKET_ENTITIES if sampled_pawns < MAX_SAMPLED_PAWNS => {
					let decoded = field_ops::decode_packet_entities(&schema, &mut entity_classes, &message.payload)?;
					for entry in &decoded.entries {
						let codec::Command::Create {
							class_id, ref fields, ..
						} = entry.command
						else {
							continue;
						};
						if class_id != pawn_class_id || sampled_pawns >= MAX_SAMPLED_PAWNS {
							continue;
						}
						let mut overlaid = baselines_by_id.get(&pawn_class_id).cloned().unwrap_or_default();
						for fv in fields {
							overlaid.insert(fv.path, fv.value.clone());
						}
						let slot_count = match overlaid.get(&secondary_slots_path) {
							Some(bits) => field_ops::decode_u32(&schema, pawn_class_id, &secondary_slots_path, bits)?,
							None => 0,
						};
						if slot_count < 1 {
							continue;
						}

						let candidate: Vec<ExtractedField> = overlaid
							.into_iter()
							.filter_map(|(field_path, bits)| {
								let desc = named.describe_path(pawn_class_id, &field_path);
								is_pawn_static_ag2_field(&desc).then_some(ExtractedField {
									path: field_path,
									name: desc,
									bits,
								})
							})
							.collect();
						ensure!(
							!candidate.is_empty(),
							"armed CCSPlayerPawn create at entity {} produced no static AG2 fields",
							entry.index
						);
						if let Some(ref expected) = pawn_static_ag2 {
							ensure!(
								&candidate == expected,
								"armed CCSPlayerPawn static AG2 mismatch at entity {} (sample {})",
								entry.index,
								sampled_pawns + 1
							);
						} else {
							pawn_static_ag2 = Some(candidate);
						}
						sampled_pawns += 1;
					}
				}
				_ => {}
			}
		}
	}

	let task_format = anim_task_types_table
		.format
		.clone()
		.context("demo has no AnimTaskTypes table")?;
	let task_entries = anim_task_types_table.decoded_items(ANIM_TASK_TYPES_TABLE)?;
	ensure!(
		task_entries.len() == EXPECTED_ANIM_TASK_TYPES,
		"expected {EXPECTED_ANIM_TASK_TYPES} {ANIM_TASK_TYPES_TABLE} entries, got {}",
		task_entries.len()
	);
	let anim_task_types = ExtractedAnimTaskTypes {
		flags: task_format.flags,
		fixed_size: task_format.fixed_size,
		size_bits: task_format.size_bits,
		varint_bitcounts: task_format.varint_bitcounts,
		data_compressed: anim_task_types_table.data_compressed,
		entries: task_entries,
	};

	let asset_format = anim_asset_data_table
		.format
		.clone()
		.context("demo has no AnimAssetData table")?;
	let asset_items = anim_asset_data_table.decoded_items(ANIM_ASSET_DATA_TABLE)?;
	// Look up strictly by exact key name; map entities (e.g. chickens on de_anubis) can occupy earlier indices.
	let graph_bytes = asset_items
		.iter()
		.find(|(key, _)| key == WORLDMODEL_GRAPH_KEY)
		.map(|(_, data)| data)
		.with_context(|| format!("{ANIM_ASSET_DATA_TABLE} missing {WORLDMODEL_GRAPH_KEY}"))?;
	let (worldmodel_graph_version, worldmodel_graph_resources) = parse_worldmodel_graph(graph_bytes)?;
	ensure!(
		!worldmodel_graph_resources.is_empty(),
		"{WORLDMODEL_GRAPH_KEY} contains no resources"
	);
	let character_skeleton_data = asset_items
		.into_iter()
		.find(|(key, _)| key == CHARACTER_SKELETON_KEY)
		.map(|(_, data)| data)
		.with_context(|| format!("{ANIM_ASSET_DATA_TABLE} missing {CHARACTER_SKELETON_KEY}"))?;
	ensure!(
		!character_skeleton_data.is_empty(),
		"{CHARACTER_SKELETON_KEY} payload is empty"
	);
	let anim_asset_data = ExtractedAnimAssetData {
		flags: asset_format.flags,
		fixed_size: asset_format.fixed_size,
		size_bits: asset_format.size_bits,
		varint_bitcounts: asset_format.varint_bitcounts,
		data_compressed: anim_asset_data_table.data_compressed,
		worldmodel_graph_version,
		worldmodel_graph_resources,
		character_skeleton_data,
	};

	let pawn_static_ag2 = pawn_static_ag2.context("demo had no armed CCSPlayerPawn creates to sample")?;
	ensure!(sampled_pawns >= 1, "demo had no sampled armed CCSPlayerPawn creates");

	let baselines = baselines_by_id
		.into_iter()
		.map(|(class_id, fields)| (schema.class_name(class_id).to_string(), fields))
		.collect();

	Ok(Extracted14155 {
		header,
		schema,
		named,
		anim_task_types,
		anim_asset_data,
		pawn_static_ag2,
		baselines,
	})
}

fn load_prev_schema(path: &Path) -> Result<(Schema, NamedSchema)> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;
	let patch = demo::patch_version(&demo)?;
	ensure!(
		(PREV_ERA_FIRST..=PREV_ERA_LAST).contains(&patch),
		"{} has patch {}, expected {}..={}",
		path.display(),
		demo::format_patch(patch),
		demo::format_patch(PREV_ERA_FIRST),
		demo::format_patch(PREV_ERA_LAST)
	);
	let schema = Schema::from_demo(&demo).with_context(|| format!("read schema from {}", path.display()))?;
	let named = NamedSchema::from_schema(&schema).with_context(|| format!("index schema from {}", path.display()))?;
	Ok((schema, named))
}

fn should_skip_baseline_leaf(leaf_var_name: &str) -> bool {
	leaf_var_name == "m_nDeployTick"
		|| leaf_var_name == "m_nSerializePoseRecipeAG2ActiveSlot"
		|| leaf_var_name.starts_with("m_SerializePoseRecipeAG2")
}

fn is_zero_or_rejected_baseline_value(value: &Value) -> bool {
	match value {
		Value::Bool(false) | Value::U32(0) | Value::I32(0) | Value::U64(0) => true,
		Value::F32(v) if *v == 0.0 => true,
		Value::Vec3(v) if *v == [0.0; 3] => true,
		// Reject all strings: empty strings are default, non-empty strings carry match-specific state.
		Value::String(_) => true,
		_ => false,
	}
}

fn derive_baseline_defaults(
	demos: &[Extracted14155],
	prev_schema: &Schema,
	prev_named: &NamedSchema,
) -> Result<Vec<ClassBaselineDefaultsJson>> {
	let target_schema = &demos[0].schema;
	let target_named = &demos[0].named;
	let mapper = SchemaMapper::new(
		prev_schema,
		target_schema,
		prev_named,
		target_named,
		BTreeMap::new(),
		RULES_14141_TO_14155,
	);

	let mut class_counts: BTreeMap<&str, usize> = BTreeMap::new();
	for demo in demos {
		for class_name in demo.baselines.keys() {
			*class_counts.entry(class_name.as_str()).or_default() += 1;
		}
	}

	let mut out = Vec::new();
	for (class_name, count) in class_counts {
		if count < 2 || prev_named.class_id(class_name).is_none() {
			continue;
		}
		let target_class = target_named
			.class_id(class_name)
			.with_context(|| format!("baseline class {class_name} missing from 14155 schema"))?;
		let class_maps: Vec<&BTreeMap<FieldPath, Bits>> =
			demos.iter().filter_map(|d| d.baselines.get(class_name)).collect();
		let first_map = class_maps[0];

		let mut kept_fields = Vec::new();
		for (path, bits) in first_map {
			if !class_maps[1..].iter().all(|other| other.get(path) == Some(bits)) {
				continue;
			}
			if !mapper.is_new(target_class, path) {
				continue;
			}
			if let Some(leaf) = target_named.leaf_var_name(target_class, path)
				&& should_skip_baseline_leaf(leaf)
			{
				continue;
			}
			let value = field_ops::decode_value(target_schema, target_class, path, bits)?;
			if is_zero_or_rejected_baseline_value(&value) {
				continue;
			}
			let name = target_named.describe_path(target_class, path);
			println!("baselineDefaults: {name} = {value:?}");
			kept_fields.push(EncodedFieldJson {
				path: path.as_slice().to_vec(),
				name,
				bit_len: bits.len(),
				bits: BASE64.encode(bits.bytes()),
			});
		}

		if !kept_fields.is_empty() {
			out.push(ClassBaselineDefaultsJson {
				class_name: class_name.to_string(),
				fields: kept_fields,
			});
		}
	}

	Ok(out)
}

fn run_14155(demos: &[PathBuf], prev_demo: &Path, output: &Path) -> Result<()> {
	ensure!(
		demos.len() >= 2,
		"14155 reference extraction requires at least 2 demos, got {}",
		demos.len()
	);
	let (prev_schema, prev_named) = load_prev_schema(prev_demo)?;

	let mut extracted = Vec::with_capacity(demos.len());
	for path in demos {
		extracted
			.push(extract_14155_one(path).with_context(|| format!("extract 14155 reference from {}", path.display()))?);
	}

	let first_path = &demos[0];
	let reference = &extracted[0];
	for (other_path, candidate) in demos[1..].iter().zip(&extracted[1..]) {
		verify_header_invariance(first_path, &reference.header, other_path, &candidate.header)?;
		ensure!(
			candidate.anim_task_types == reference.anim_task_types,
			"AnimTaskTypes mismatch between {} and {}",
			first_path.display(),
			other_path.display()
		);
		ensure!(
			candidate.anim_asset_data == reference.anim_asset_data,
			"AnimAssetData mismatch between {} and {}",
			first_path.display(),
			other_path.display()
		);
		ensure!(
			candidate.pawn_static_ag2 == reference.pawn_static_ag2,
			"pawnStaticAg2 mismatch between {} and {}",
			first_path.display(),
			other_path.display()
		);
	}

	let pawn_class_id = reference
		.named
		.class_id("CCSPlayerPawn")
		.context("14155 schema missing CCSPlayerPawn")?;
	for field in &reference.pawn_static_ag2 {
		let decoded = field_ops::decode_value(&reference.schema, pawn_class_id, &field.path, &field.bits)?;
		println!(
			"pawnStaticAg2: {} ({:?}, {} bits) = {decoded:?}",
			field.name,
			field.path.as_slice(),
			field.bits.len()
		);
	}

	let baseline_defaults = derive_baseline_defaults(&extracted, &prev_schema, &prev_named)?;

	let json = Target14155Json {
		patch_version: reference.header.patch_version,
		build_num: reference.header.build_num,
		max_classes: reference.header.max_classes,
		send_tables: BASE64.encode(&reference.header.send_tables),
		class_info: BASE64.encode(&reference.header.class_info),
		anim_task_types: AnimTaskTypesJson {
			flags: reference.anim_task_types.flags,
			fixed_size: reference.anim_task_types.fixed_size,
			size_bits: reference.anim_task_types.size_bits,
			varint_bitcounts: reference.anim_task_types.varint_bitcounts,
			data_compressed: reference.anim_task_types.data_compressed,
			entries: reference
				.anim_task_types
				.entries
				.iter()
				.map(|(key, data)| StringTableEntryJson {
					key: key.clone(),
					data: BASE64.encode(data),
				})
				.collect(),
		},
		anim_asset_data: AnimAssetDataJson {
			flags: reference.anim_asset_data.flags,
			fixed_size: reference.anim_asset_data.fixed_size,
			size_bits: reference.anim_asset_data.size_bits,
			varint_bitcounts: reference.anim_asset_data.varint_bitcounts,
			data_compressed: reference.anim_asset_data.data_compressed,
			worldmodel_graph_key: WORLDMODEL_GRAPH_KEY.to_string(),
			worldmodel_graph_version: reference.anim_asset_data.worldmodel_graph_version,
			worldmodel_graph_resources: reference.anim_asset_data.worldmodel_graph_resources.clone(),
			character_skeleton_key: CHARACTER_SKELETON_KEY.to_string(),
			character_skeleton_data: BASE64.encode(&reference.anim_asset_data.character_skeleton_data),
		},
		pawn_static_ag2: reference
			.pawn_static_ag2
			.iter()
			.map(EncodedFieldJson::from_extracted)
			.collect(),
		baseline_defaults,
	};
	write_pretty_json(output, &json)?;

	let total_baseline_fields: usize = json.baseline_defaults.iter().map(|c| c.fields.len()).sum();
	println!(
		"wrote {} ({} demos verified invariant: patch {}, build {}, max_classes {}, animTaskTypes {}, worldmodelGraphResources {}, pawnStaticAg2 {}, baselineDefaults {} fields across {} classes)",
		output.display(),
		demos.len(),
		demo::format_patch(reference.header.patch_version as i32),
		reference.header.build_num,
		reference.header.max_classes,
		json.anim_task_types.entries.len(),
		json.anim_asset_data.worldmodel_graph_resources.len(),
		json.pawn_static_ag2.len(),
		total_baseline_fields,
		json.baseline_defaults.len(),
	);
	Ok(())
}

fn main() -> Result<()> {
	let cli = Cli::parse();
	match cli.command {
		Command::Ref14089 { demos, output } => run_14089(&demos, &output),
		Command::Ref14155 {
			demos,
			prev_demo,
			output,
		} => run_14155(&demos, &prev_demo, &output),
	}
}
