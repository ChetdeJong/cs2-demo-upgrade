use super::TARGET_PATCH;
use super::port::{MOVED_MODEL_PREFIX, TargetBundle, manifest_field_for};
use crate::assets::Remap14155;
use crate::codec::{self, Command, EntityClasses, Path, Schema};
use crate::convert::common::is_animation_frame;
use crate::convert::field_ops;
use crate::convert::manifest;
use crate::convert::resource;
use crate::convert::schema_map::{FastMap, NamedSchema};
use crate::convert::string_tables::{
	self, ANIM_TASK_TYPES_TABLE, INSTANCE_BASELINE_TABLE, SeekTable, StringTableSnapshot, USERINFO_TABLE,
};
use crate::demo::packet::{self, field, msg};
use crate::demo::stringtable::{self, TableFormat};
use crate::demo::{self, Demo, cmd, netmsg, pb};
use anyhow::{Context, Result, bail, ensure};

fn check_manifest_paths(paths: &[String], remap: &Remap14155) -> Result<()> {
	for path in paths {
		let id = resource::resource_id(path.strip_suffix("_c").unwrap_or(path));
		ensure!(
			!remap.path_map.contains_key(&id),
			"manifest still contains unmapped moved path {path}"
		);
		ensure!(
			!path.starts_with(MOVED_MODEL_PREFIX) || remap.known_ids.contains(&id),
			"manifest still contains dropped moved path {path}"
		);
	}
	Ok(())
}

fn check_manifest(stored: &[u8], remap: &Remap14155) -> Result<()> {
	check_manifest_paths(&manifest::list_files(stored)?, remap)
}

fn check_userinfo_bytes(value: &[u8]) -> Result<()> {
	ensure!(
		string_tables::rewrite_userinfo_value(value)?.is_none(),
		"userinfo entry still has legacy 0xFF00 userid"
	);
	Ok(())
}

fn check_table_entries<'a>(
	schema: &Schema,
	table_name: &str,
	entries: impl ExactSizeIterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
	expected_anim_tasks: Option<&[(String, Vec<u8>)]>,
	source_label: &str,
) -> Result<()> {
	match table_name {
		INSTANCE_BASELINE_TABLE => {
			for (key, data) in entries {
				if let (Some(k), Some(v)) = (key, data) {
					string_tables::check_baseline_roundtrip(schema, k, v)?;
				}
			}
		}
		USERINFO_TABLE => {
			for (_, data) in entries {
				if let Some(v) = data {
					check_userinfo_bytes(v)?;
				}
			}
		}
		ANIM_TASK_TYPES_TABLE => {
			if let Some(expected) = expected_anim_tasks {
				ensure!(
					entries.len() == expected.len(),
					"{source_label} {ANIM_TASK_TYPES_TABLE} has {} entries, expected {}",
					entries.len(),
					expected.len()
				);
				for ((key, data), (exp_key, exp_val)) in entries.zip(expected) {
					let Some(k) = key else {
						bail!("{source_label} {ANIM_TASK_TYPES_TABLE} entry missing key");
					};
					let actual_bytes = data.unwrap_or(&[]);
					ensure!(
						k == exp_key.as_bytes() && actual_bytes == exp_val.as_slice(),
						"{source_label} {ANIM_TASK_TYPES_TABLE} entry mismatch for {exp_key}"
					);
				}
			}
		}
		_ => {}
	}
	Ok(())
}

fn check_snapshot(
	schema: &Schema,
	bytes: &[u8],
	expected_anim_tasks: &[(String, Vec<u8>)],
) -> Result<StringTableSnapshot> {
	let snap = StringTableSnapshot::decode(bytes)?;
	let mut anim_table_found = false;
	for table in &snap.tables {
		let Some(name) = table.name.as_deref() else {
			continue;
		};
		if name == ANIM_TASK_TYPES_TABLE {
			anim_table_found = true;
		}
		let items = table
			.items
			.iter()
			.map(|item| (item.key.as_deref().map(str::as_bytes), item.data.as_deref()));
		check_table_entries(schema, name, items, Some(expected_anim_tasks), "snapshot")?;
	}
	ensure!(anim_table_found, "snapshot lacks {ANIM_TASK_TYPES_TABLE}");
	Ok(snap)
}

fn check_table_stream(
	schema: &Schema,
	data: &[u8],
	count: i32,
	format: &TableFormat,
	expected_anim_tasks: Option<&[(String, Vec<u8>)]>,
) -> Result<()> {
	let update = stringtable::decode(data, count, format)?;
	let decoded_values: Vec<Option<std::borrow::Cow<'_, [u8]>>> = update
		.entries
		.iter()
		.map(|e| e.value.as_ref().map(|v| v.data()).transpose())
		.collect::<Result<_>>()?;
	let entries = update
		.entries
		.iter()
		.zip(&decoded_values)
		.map(|(entry, value)| (entry.key.as_ref().map(|k| k.full.as_slice()), value.as_deref()));
	check_table_entries(schema, &format.name, entries, expected_anim_tasks, "stream")
}

pub fn check_output(src: &Demo<'_>, out: &Demo<'_>) -> Result<()> {
	let header = out
		.first(cmd::FILE_HEADER)
		.context("output has no DEM_FileHeader")?
		.data()?;
	let patch = pb::get_varint(&header, field::FILE_HEADER_PATCH_VERSION)?.map_or(0, pb::int32);
	ensure!(
		patch as u32 == TARGET_PATCH,
		"output header has patch version {}",
		demo::format_patch(patch)
	);

	let target = TargetBundle::load()?;
	let build_num = pb::get_varint(&header, field::FILE_HEADER_BUILD_NUM)?.unwrap_or(0) as u32;
	ensure!(
		build_num == target.build_num,
		"output header has build_num {build_num}, expected {}",
		target.build_num
	);

	let out_st = out.first(cmd::SEND_TABLES).context("output lacks DEM_SendTables")?;
	let out_ci = out.first(cmd::CLASS_INFO).context("output lacks DEM_ClassInfo")?;
	ensure!(
		out_st.data()?.as_ref() == target.send_tables.as_slice(),
		"output DEM_SendTables does not match embedded 14155 target"
	);
	ensure!(
		out_ci.data()?.as_ref() == target.class_info.as_slice(),
		"output DEM_ClassInfo does not match embedded 14155 target"
	);
	ensure!(
		!out.frames.iter().any(|f| is_animation_frame(f.cmd)),
		"output still contains animation frames"
	);

	let src_non_anim = src.frames.iter().filter(|f| !is_animation_frame(f.cmd));
	let mut out_iter = out.frames.iter();
	for src_frame in src_non_anim {
		let out_frame = out_iter.next().context("output ended early")?;
		ensure!(
			(src_frame.cmd, src_frame.tick) == (out_frame.cmd, out_frame.tick),
			"frame {} changed kind or tick",
			src_frame.index
		);
	}
	ensure!(out_iter.next().is_none(), "output has extra frames");

	let schema = Schema::from_demo(out)?;
	let named = NamedSchema::from_schema(&schema)?;
	let mut is_model_field: FastMap<(u32, Path), bool> = FastMap::default();
	let mut live_classes = EntityClasses::default();
	let mut tables: Vec<TableFormat> = Vec::new();
	let mut seek_table: Option<SeekTable> = None;
	let mut signon_anim_created = false;

	for frame in &out.frames {
		let ctx = || frame.describe();
		match frame.cmd {
			cmd::STRING_TABLES => {
				check_snapshot(&schema, &frame.data()?, &target.anim_task_types.items).with_context(ctx)?;
			}
			cmd::SPAWN_GROUPS => {
				let data = frame.data()?;
				for fl in pb::fields(&data) {
					let fl = fl?;
					if let (field::SPAWN_GROUPS_MSGS, Some(entry_bytes)) = (fl.number, fl.bytes()) {
						let stream = netmsg::split(entry_bytes).with_context(ctx)?;
						for message in &stream.messages {
							if let Some(tag) = manifest_field_for(message.msg_type)
								&& let Some(manifest_bytes) = pb::get_bytes(&message.payload, tag).with_context(ctx)?
							{
								check_manifest(manifest_bytes, &target.remap).with_context(ctx)?;
							}
						}
					}
				}
			}
			cmd::PACKET | cmd::SIGNON_PACKET | cmd::FULL_PACKET => {
				let is_full_packet = frame.cmd == cmd::FULL_PACKET;
				let data = frame.data()?;
				if is_full_packet && let Some(st_bytes) = pb::get_bytes(&data, field::FULL_PACKET_STRING_TABLE)? {
					let snap = check_snapshot(&schema, st_bytes, &target.anim_task_types.items).with_context(ctx)?;
					seek_table = SeekTable::from_snapshot(frame.tick_i32(), &snap);
				}

				let stream = netmsg::split(packet::stream(frame.cmd, &data)?).with_context(ctx)?;
				for message in &stream.messages {
					if let Some(manifest_tag) = manifest_field_for(message.msg_type)
						&& let Some(manifest_bytes) = pb::get_bytes(&message.payload, manifest_tag)?
					{
						check_manifest(manifest_bytes, &target.remap).with_context(ctx)?;
					}
					match message.msg_type {
						msg::SVC_SERVER_INFO => {
							let proto =
								pb::get_varint(&message.payload, field::SERVER_INFO_PROTOCOL)?.map_or(0, pb::int32);
							ensure!(
								proto as u32 == TARGET_PATCH,
								"{}: svc_ServerInfo has protocol {}",
								ctx(),
								demo::format_patch(proto)
							);
							let max_classes =
								pb::get_varint(&message.payload, field::SERVER_INFO_MAX_CLASSES)?.unwrap_or(0) as u32;
							ensure!(
								max_classes == target.max_classes,
								"{}: svc_ServerInfo has max_classes {max_classes}, expected {}",
								ctx(),
								target.max_classes
							);
						}
						msg::SVC_CLEAR_ALL_STRING_TABLES if !is_full_packet => {
							tables.clear();
						}
						msg::SVC_CREATE_STRING_TABLE if !is_full_packet => {
							let fmt = string_tables::parse_table_format(&message.payload)?;
							let (table_data, count, _) = string_tables::decode_create_data(&message.payload)?;
							if fmt.name == ANIM_TASK_TYPES_TABLE && frame.cmd == cmd::SIGNON_PACKET {
								signon_anim_created = true;
							}
							check_table_stream(&schema, &table_data, count, &fmt, Some(&target.anim_task_types.items))
								.with_context(ctx)?;
							tables.push(fmt);
						}
						msg::SVC_UPDATE_STRING_TABLE if !is_full_packet => {
							let (table_id, table_data, count) = string_tables::decode_update_data(&message.payload)?;
							let fmt = usize::try_from(table_id)
								.ok()
								.and_then(|id| tables.get(id))
								.context("update of unknown string table")?
								.clone();
							check_table_stream(&schema, table_data, count, &fmt, None).with_context(ctx)?;
							if fmt.name == INSTANCE_BASELINE_TABLE
								&& let Some(seek) = &mut seek_table
							{
								seek.apply_update(table_data, count, &fmt).with_context(ctx)?;
							}
						}
						msg::SVC_PACKET_ENTITIES => {
							let mut state = if is_full_packet {
								live_classes.clone()
							} else {
								std::mem::take(&mut live_classes)
							};
							let before_pvs = (!is_full_packet).then(|| state.clone());
							let decoded = field_ops::decode_packet_entities(&schema, &mut state, &message.payload)
								.with_context(ctx)?;
							if let Some(before) = &before_pvs {
								ensure!(
									before.first_out_of_pvs(&decoded.entries).is_none(),
									"{}: delta packet updates an out-of-PVS entity",
									ctx()
								);
							}
							let expected_serialized = codec::serialized_entities(&decoded.entries, &decoded.field_bits);
							let actual_serialized =
								pb::get_bytes(&message.payload, field::PACKET_ENTITIES_SERIALIZED_ENTITIES)?
									.unwrap_or_default();
							ensure!(
								actual_serialized == expected_serialized.as_slice(),
								"{}: serialized_entities does not match entity_data",
								ctx()
							);

							for entry in &decoded.entries {
								let (class_id, fields) = match &entry.command {
									Command::Create { class_id, fields, .. } => (*class_id, fields),
									Command::Update { fields, .. } => (
										state.get(entry.index).with_context(|| {
											format!("{}: update of unknown entity {}", ctx(), entry.index)
										})?,
										fields,
									),
									_ => continue,
								};
								for fv in fields {
									let is_model = *is_model_field.entry((class_id, fv.path)).or_insert_with(|| {
										named
											.describe_path(class_id, &fv.path)
											.ends_with("m_modelState/m_hModel")
									});
									if is_model {
										ensure!(
											!target
												.remap
												.id_map
												.contains_key(&field_ops::read_resource_id(&fv.value)),
											"{}: {} still references an old unmapped model",
											ctx(),
											named.describe_path(class_id, &fv.path)
										);
									}
								}
							}

							if !is_full_packet {
								live_classes = state;
							}
						}
						_ => {}
					}
				}
			}
			_ => {}
		}
	}

	ensure!(
		signon_anim_created,
		"output lacks sign-on svc_CreateStringTable for {ANIM_TASK_TYPES_TABLE}"
	);
	Ok(())
}
