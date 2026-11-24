mod entity_patch;
mod pawn_state;
mod weapon_anim;

use crate::assets::{self, Reference14089};
use crate::codec::{self, Command, EntityClasses, Entry, Schema};
use crate::convert::manifest;
use crate::convert::port_14089::entity_patch::{
	EntityCreateHistory, NativeExtras, OutputVerifier, PE_ENTITY_DATA, PE_HAS_PVS_VIS_BITS, PE_SERIALIZED_ENTITIES,
	PE_UPDATED_ENTRIES, decode_packet_entities, patch_silenced_shot,
};
use crate::convert::port_14089::pawn_state::{PawnAppearanceTracker, PawnVelocityTracker};
use crate::convert::port_14089::weapon_anim::WeaponAnimTracker;
use crate::convert::progress::{self, Progress};
use crate::convert::resource;
use crate::convert::schema_map::{NamedSchema, SchemaMapper};
use crate::convert::string_tables::{self, BaselineDecision, BaselineRewriter};
use crate::demo::packet::{self, field, msg};
use crate::demo::{Demo, DemoWriter, Frame, NetMessage, cmd, netmsg, pb};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Seek, Write};

pub const SOURCE_FIRST: i32 = 13948;
pub const SOURCE_LAST: i32 = 14088;
pub const TARGET_PATCH: u32 = 14089;

// Still declared in 14089's schema, but instantiating one crashes clients missing the old C4 panorama layout.
const REMOVED_CLASSES: &[&str] = &["CInfoOffscreenPanoramaTexture"];

// Top-level field renames between pre-14089 and 14089 schemas.
const FIELD_RENAMES: &[(&str, &str)] = &[("m_Entity_hLightProbeTexture", "m_Entity_hLightProbeTexture_AmbientCube")];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnimationFrames {
	/// Keep animation frames for classes present in 14089 (required for direct playback in CS2 1.41.2.9).
	Kept,
	/// Drop all animation frames (for chaining into 14155).
	Dropped,
}

#[derive(Default, Debug)]
pub struct Report {
	pub patch_from: i32,
	pub frames: usize,
	pub bytes_out: u64,
	pub entities_removed: BTreeMap<String, u64>,
	pub baselines_removed: u64,
	pub animation_frames_removed: u64,
	pub states_written: BTreeMap<u32, u64>,
	pub fields_copied: u64,
	pub fields_requantised: u64,
	pub fields_dropped: BTreeMap<String, u64>,
	pub models_remapped: u64,
	pub manifest_added: u64,
	pub unknown_pawn_models: u64,
}

struct TargetBundle {
	reference: Reference14089,
	schema: Schema,
	named: NamedSchema,
	manifest_additions: Vec<String>,
	weapon_model_map: BTreeMap<u64, u64>,
}

impl TargetBundle {
	fn load() -> Result<Self> {
		let reference = assets::reference_14089()?;
		ensure!(
			reference.patch_version == TARGET_PATCH,
			"embedded 14089 reference has patch_version {}",
			reference.patch_version
		);
		let schema = Schema::from_frames(&reference.send_tables, &reference.class_info)?;
		let named = NamedSchema::from_schema(&schema)?;
		let manifest_additions = assets::manifest_14089()?;
		let weapon_model_map = assets::phase2_weapons_14089()?
			.into_iter()
			.map(|name| {
				(
					resource::resource_id(&format!("weapons/models/{name}.vmdl")),
					resource::resource_id(&format!("phase2/weapons/models/{name}_ag2.vmdl")),
				)
			})
			.collect();
		Ok(Self {
			reference,
			schema,
			named,
			manifest_additions,
			weapon_model_map,
		})
	}
}

fn read_patch_version(demo: &Demo<'_>) -> Result<i32> {
	let header = demo
		.first(cmd::FILE_HEADER)
		.context("demo has no DEM_FileHeader")?
		.data()?;
	Ok(pb::get_varint(&header, field::FILE_HEADER_PATCH_VERSION)?.map_or(0, pb::int32))
}

fn is_animation_frame(frame_cmd: u32) -> bool {
	matches!(frame_cmd, cmd::ANIMATION_DATA | cmd::ANIMATION_HEADER)
}

fn parse_baseline_key(key: &[u8]) -> Result<(u32, Option<&str>)> {
	let text = std::str::from_utf8(key).context("baseline key is not UTF-8")?;
	let (class_str, suffix) = match text.split_once(':') {
		Some((c, s)) => (c, Some(s)),
		None => (text, None),
	};
	let class_id = class_str
		.parse::<u32>()
		.with_context(|| format!("invalid baseline key {text:?}"))?;
	Ok((class_id, suffix))
}

type BaselinePair = (Vec<u8>, Vec<u8>);

struct Port14089<'a> {
	target: &'a TargetBundle,
	source_schema: &'a Schema,
	dropped_classes: HashSet<u32>,
	mapper: SchemaMapper<'a>,
	baselines: BaselineRewriter,
	baseline_cache: HashMap<BaselinePair, BaselinePair>,
	weapon_anim: WeaponAnimTracker<'a>,
	pawn_velocity: PawnVelocityTracker<'a>,
	pawn_appearance: PawnAppearanceTracker<'a>,
	native_extras: NativeExtras<'a>,
	output_verifier: OutputVerifier<'a>,
	source_classes: EntityClasses,
	output_classes: EntityClasses,
	server_tick: u32,
	headers_patched: usize,
	server_infos_patched: usize,
	send_tables_replaced: usize,
	class_infos_replaced: usize,
	report: Report,
}

impl<'a> Port14089<'a> {
	fn new(
		target: &'a TargetBundle,
		source_schema: &'a Schema,
		source_named: &'a NamedSchema,
		patch_from: i32,
		total_frames: usize,
	) -> Result<Self> {
		let mapper = SchemaMapper::new(
			source_schema,
			&target.schema,
			source_named,
			&target.named,
			target.weapon_model_map.clone(),
			FIELD_RENAMES,
		);
		let dropped_classes: HashSet<u32> = source_named
			.classes()
			.filter(|&(class_id, name)| mapper.map_class_opt(class_id).is_none() || REMOVED_CLASSES.contains(&name))
			.map(|(class_id, _)| class_id)
			.collect();

		let report = Report {
			patch_from,
			frames: total_frames,
			..Default::default()
		};

		Ok(Self {
			target,
			source_schema,
			dropped_classes,
			mapper,
			baselines: BaselineRewriter::default(),
			baseline_cache: HashMap::new(),
			weapon_anim: WeaponAnimTracker::new(source_schema, source_named, &target.named),
			pawn_velocity: PawnVelocityTracker::new(source_schema, source_named, &target.named)?,
			pawn_appearance: PawnAppearanceTracker::new(&target.schema, &target.named)?,
			native_extras: NativeExtras::new(source_named, &target.named)?,
			output_verifier: OutputVerifier::new(
				&target.schema,
				&target.named,
				REMOVED_CLASSES,
				target.weapon_model_map.clone(),
			),
			source_classes: EntityClasses::default(),
			output_classes: EntityClasses::default(),
			server_tick: 0,
			headers_patched: 0,
			server_infos_patched: 0,
			send_tables_replaced: 0,
			class_infos_replaced: 0,
			report,
		})
	}

	fn patch_file_header(&mut self, data: &[u8]) -> Result<Vec<u8>> {
		let (patched, replaced) = pb::set_varint(data, field::FILE_HEADER_PATCH_VERSION, u64::from(TARGET_PATCH))?;
		ensure!(replaced == 1, "DEM_FileHeader has {replaced} patch_version fields");
		let (patched, _) = pb::set_varint(
			&patched,
			field::FILE_HEADER_BUILD_NUM,
			u64::from(self.target.reference.build_num),
		)?;
		ensure!(
			pb::get_varint(&patched, field::FILE_HEADER_PATCH_VERSION)? == Some(u64::from(TARGET_PATCH)),
			"output header patch_version mismatch"
		);
		self.headers_patched += 1;
		Ok(patched)
	}

	fn patch_server_info(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
		self.server_infos_patched += 1;
		let (patched, replaced) = pb::set_varint(payload, field::SERVER_INFO_PROTOCOL, u64::from(TARGET_PATCH))?;
		ensure!(replaced == 1, "svc_ServerInfo has {replaced} protocol fields");
		let (patched, _) = pb::set_varint(
			&patched,
			field::SERVER_INFO_MAX_CLASSES,
			u64::from(self.target.reference.max_classes),
		)?;
		match pb::get_bytes(&patched, field::SERVER_INFO_GAME_SESSION_MANIFEST)? {
			Some(stored) => {
				let (updated, added) = manifest::append_missing(stored, &self.target.manifest_additions)?;
				self.report.manifest_added += added;
				Ok(pb::set_bytes(&patched, field::SERVER_INFO_GAME_SESSION_MANIFEST, &updated)?.0)
			}
			None => Ok(patched),
		}
	}

	fn convert_baseline_entry(
		&mut self,
		key: &[u8],
		data: &[u8],
		record_pawn_baseline: bool,
	) -> Result<BaselineDecision> {
		let (source_class, suffix) = parse_baseline_key(key)?;
		if self.dropped_classes.contains(&source_class) {
			return Ok(BaselineDecision::Drop);
		}

		let cache_key = (key.to_vec(), data.to_vec());
		let (new_key, new_data) = if let Some(hit) = self.baseline_cache.get(&cache_key) {
			hit.clone()
		} else {
			let (source_fields, _) = codec::decode_fields(self.source_schema, source_class, data)?;
			let (target_class, mut target_fields) = self.mapper.map_fields(source_class, &source_fields)?;
			self.native_extras.apply_to_baseline(target_class, &mut target_fields);

			let encoded = codec::encode_fields(&target_fields, None)?;
			let (roundtrip, _) =
				codec::decode_fields(&self.target.schema, target_class, &encoded).context("decode ported baseline")?;
			ensure!(
				roundtrip == target_fields,
				"ported baseline for {} failed decode-back check",
				self.source_schema.class_name(source_class)
			);

			let formatted_key = match suffix {
				Some(s) => format!("{target_class}:{s}").into_bytes(),
				None => target_class.to_string().into_bytes(),
			};
			let pair = (formatted_key, encoded);
			self.baseline_cache.insert(cache_key, pair.clone());
			pair
		};

		if record_pawn_baseline && suffix.is_none() {
			let target_class: u32 = std::str::from_utf8(&new_key)?.parse()?;
			let (decoded, _) = codec::decode_fields(&self.target.schema, target_class, &new_data)?;
			self.pawn_appearance.record_baseline(target_class, &decoded)?;
		}

		Ok(BaselineDecision::Replace {
			key: new_key,
			data: new_data,
		})
	}

	fn rewrite_snapshot(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
		let (rewritten, removed) =
			string_tables::rewrite_baseline_snapshot(bytes, |k, v| self.convert_baseline_entry(k, v, false))?;
		self.report.baselines_removed += removed;
		Ok(rewritten)
	}

	fn port_packet_frame(
		&mut self,
		frame: &Frame<'_>,
		mut history: Option<&mut EntityCreateHistory<'_, '_>>,
	) -> Result<Vec<u8>> {
		let is_full_packet = frame.cmd == cmd::FULL_PACKET;
		let mut data = frame.data()?.into_owned();
		if is_full_packet && let Some(snapshot_bytes) = pb::get_bytes(&data, field::FULL_PACKET_STRING_TABLE)? {
			let patched = self.rewrite_snapshot(snapshot_bytes)?;
			data = pb::set_bytes(&data, field::FULL_PACKET_STRING_TABLE, &patched)?.0;
		}

		let mut stream = netmsg::split(packet::stream(frame.cmd, &data)?)?;
		if let Some(tick_msg) = stream.messages.iter().find(|m| m.msg_type == msg::NET_TICK) {
			self.server_tick = pb::get_varint(&tick_msg.payload, field::NET_TICK_TICK)?.unwrap_or(0) as u32;
		}

		// Checkpoints decode against live entity state without mutating it.
		let mut live_source = if is_full_packet {
			self.source_classes.clone()
		} else {
			std::mem::take(&mut self.source_classes)
		};

		let mut stream_changed = false;
		for message in &mut stream.messages {
			let replacement = match message.msg_type {
				msg::SVC_SERVER_INFO => Some(self.patch_server_info(&message.payload)?),
				msg::SVC_CLEAR_ALL_STRING_TABLES | msg::SVC_CREATE_STRING_TABLE | msg::SVC_UPDATE_STRING_TABLE
					if !is_full_packet =>
				{
					let mut baselines = std::mem::take(&mut self.baselines);
					let result = baselines.rewrite_message(message, |k, v| self.convert_baseline_entry(k, v, true));
					self.baselines = baselines;
					match result? {
						Some((payload, removed)) => {
							self.report.baselines_removed += removed;
							Some(payload)
						}
						None => None,
					}
				}
				msg::SVC_PACKET_ENTITIES => Some(self.port_entity_message(
					message,
					is_full_packet,
					&mut live_source,
					frame,
					history.as_deref_mut(),
				)?),
				_ => patch_silenced_shot(message)?,
			};
			if let Some(payload) = replacement {
				message.payload = payload.into();
				stream_changed = true;
			}
		}

		if !is_full_packet {
			self.source_classes = live_source;
		}
		if stream_changed {
			data = packet::with_stream(frame.cmd, &data, &netmsg::join(&stream))?;
		}
		Ok(data)
	}

	fn port_entity_message(
		&mut self,
		message: &NetMessage,
		is_full_packet: bool,
		live_source: &mut EntityClasses,
		frame: &Frame<'_>,
		history: Option<&mut EntityCreateHistory<'_, '_>>,
	) -> Result<Vec<u8>> {
		let has_pvs = pb::get_varint(&message.payload, PE_HAS_PVS_VIS_BITS)?.map_or(0, pb::int32) != 0;
		let before_classes = live_source.clone();
		let decoded = decode_packet_entities(self.source_schema, live_source, &message.payload)?;
		if !is_full_packet && let Some(hist) = history {
			hist.record_creates(frame.index, &decoded.entries);
		}

		// 1. Drop entries belonging to classes removed in 14089.
		let kept: Vec<Entry> = decoded
			.entries
			.into_iter()
			.filter(|entry| {
				let class_id = match entry.command {
					Command::Create { class_id, .. } => Some(class_id),
					_ => before_classes.get(entry.index),
				};
				let drop = class_id.is_some_and(|c| self.dropped_classes.contains(&c));
				if drop && matches!(entry.command, Command::Create { .. }) {
					let name = self.source_schema.class_name(class_id.unwrap_or_default());
					*self.report.entities_removed.entry(name.to_string()).or_default() += 1;
				}
				!drop
			})
			.collect();

		// 2. Observe source-schema signals for weapon animation state and pawn velocity.
		let restarted_weapons = if is_full_packet {
			Vec::new()
		} else {
			self.weapon_anim.observe_packet(&kept, live_source, self.server_tick)?
		};
		let moved_pawns = if is_full_packet {
			Vec::new()
		} else {
			self.pawn_velocity.observe_packet(&kept, self.server_tick)?
		};

		// 3. Map kept entity fields onto the 14089 schema and apply per-entity fixups.
		let mut converted = Vec::with_capacity(kept.len());
		for entry in &kept {
			let command = match &entry.command {
				Command::Create {
					class_id,
					serial,
					unknown,
					fields,
				} => {
					let (new_class, mut mapped) = self.mapper.map_fields(*class_id, fields)?;
					self.pawn_appearance
						.apply_to_entity(entry.index, new_class, &mut mapped, true, is_full_packet)?;
					self.native_extras.apply_to_entity(new_class, &mut mapped);
					Command::Create {
						class_id: new_class,
						serial: *serial,
						unknown: *unknown,
						fields: mapped,
					}
				}
				Command::Update { pvs_high_bit, fields } => {
					let old_class = live_source
						.get(entry.index)
						.with_context(|| format!("update of unknown entity {}", entry.index))?;
					let (new_class, mut mapped) = self.mapper.map_fields(old_class, fields)?;
					self.pawn_appearance
						.apply_to_entity(entry.index, new_class, &mut mapped, false, is_full_packet)?;
					self.native_extras.apply_to_entity(new_class, &mut mapped);
					Command::Update {
						pvs_high_bit: *pvs_high_bit,
						fields: mapped,
					}
				}
				other => other.clone(),
			};
			converted.push(Entry {
				index: entry.index,
				command,
			});
		}

		// 4. Inject synthesized weapon animation states and pawn velocities.
		self.weapon_anim.inject_states(
			&mut converted,
			&restarted_weapons,
			live_source,
			&self.mapper,
			has_pvs,
			&mut self.report.states_written,
		)?;
		if is_full_packet {
			self.pawn_velocity.inject_checkpoint_velocities(&mut converted);
		}
		self.pawn_velocity.inject_updates(&mut converted, &moved_pawns, has_pvs);

		// 5. Drop synthesized updates targeting entities currently outside PVS.
		if !is_full_packet {
			codec::drop_out_of_pvs_updates(&mut converted, &self.output_classes.out_of_pvs_entities());
		}

		// 6. Validate output invariants against live target classes.
		let mut live_output = if is_full_packet {
			self.output_classes.clone()
		} else {
			std::mem::take(&mut self.output_classes)
		};
		live_output.follow(&converted)?;
		self.output_verifier.verify_entries(&converted, &live_output)?;
		if !is_full_packet {
			self.output_classes = live_output;
		}

		// 7. Re-encode under the 14089 schema (full decode-back verification runs post-write via `check_output`).
		let (encoded, field_bits) = codec::encode_message_entities(
			&self.target.schema,
			&message.payload,
			&converted,
			has_pvs,
			None,
			&decoded.tail,
		)?;
		let serialized = codec::serialized_entities(&converted, &field_bits);
		let entry_count = converted.len();

		let mut edits = [
			pb::Edit::bytes(PE_ENTITY_DATA, &encoded),
			pb::Edit::bytes(PE_SERIALIZED_ENTITIES, &serialized),
			pb::Edit::varint(PE_UPDATED_ENTRIES, entry_count as u64),
		];
		let mut patched = pb::set_fields(&message.payload, &mut edits)?;
		ensure!(
			edits[0].replaced == 1,
			"svc_PacketEntities has {} entity_data fields",
			edits[0].replaced
		);
		ensure!(
			edits[1].replaced == 1,
			"svc_PacketEntities has {} serialized_entities fields",
			edits[1].replaced
		);
		if edits[2].replaced == 0 && entry_count > 0 {
			pb::write_varint_field(&mut patched, PE_UPDATED_ENTRIES, entry_count as u64);
		}
		Ok(patched)
	}

	fn finish(mut self, bytes_out: u64) -> Result<Report> {
		ensure!(
			self.headers_patched == 1,
			"expected one DEM_FileHeader, patched {}",
			self.headers_patched
		);
		ensure!(self.server_infos_patched >= 1, "no svc_ServerInfo found to patch");
		ensure!(
			self.send_tables_replaced >= 1 && self.class_infos_replaced >= 1,
			"no DEM_SendTables and DEM_ClassInfo found to replace"
		);
		self.report.bytes_out = bytes_out;
		self.report.fields_copied = self.mapper.stats.fields_copied;
		self.report.fields_requantised = self.mapper.stats.fields_requantised;
		self.report.fields_dropped = self.mapper.dropped_fields();
		self.report.models_remapped = self.mapper.stats.resources_remapped;
		self.report.unknown_pawn_models = self.pawn_appearance.unknown_model_count();
		Ok(self.report)
	}
}

pub fn run<W: Write + Seek>(
	src: &Demo<'_>,
	out: W,
	animation: AnimationFrames,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<(W, Report)> {
	let patch_from = read_patch_version(src)?;
	ensure!(
		(SOURCE_FIRST..=SOURCE_LAST).contains(&patch_from),
		"demo has patch version {}: {} port only takes {}..={}",
		crate::demo::format_patch(patch_from),
		crate::demo::format_patch(TARGET_PATCH as i32),
		crate::demo::format_patch(SOURCE_FIRST),
		crate::demo::format_patch(SOURCE_LAST)
	);

	let target = TargetBundle::load()?;
	let source_schema = Schema::from_demo(src)?;
	let source_named = NamedSchema::from_schema(&source_schema)?;
	let mut port = Port14089::new(&target, &source_schema, &source_named, patch_from, src.frames.len())?;

	// Only classes missing in 14089 carry animation frames to drop; REMOVED_CLASSES have none.
	let missing_in_target: HashSet<u32> = source_named
		.classes()
		.filter(|&(class_id, _)| port.mapper.map_class_opt(class_id).is_none())
		.map(|(class_id, _)| class_id)
		.collect();
	let mut history = match animation {
		AnimationFrames::Dropped => None,
		AnimationFrames::Kept => Some(EntityCreateHistory::new(src, &source_schema, &missing_in_target)),
	};

	let mut writer = DemoWriter::new(out, src.file_info_offset, src.spawn_groups_offset)?;
	let total_frames = src.frames.len();

	for frame in &src.frames {
		progress::emit(on_progress, "port14089", frame.index, total_frames);
		let ctx = || frame.describe();
		let rewritten = match frame.cmd {
			cmd::ANIMATION_HEADER | cmd::ANIMATION_DATA => {
				let should_drop = match &mut history {
					Some(hist) => {
						let data = frame.data()?;
						let zigzag = pb::get_varint(&data, 1)?.unwrap_or(0) as u32;
						let entity_index = ((zigzag >> 1) as i32) ^ -((zigzag & 1) as i32);
						hist.belongs_to_removed_class(entity_index, frame.index, &port.source_classes)?
					}
					None => true,
				};
				if should_drop {
					port.report.animation_frames_removed += 1;
					continue;
				}
				None
			}
			cmd::FILE_HEADER => Some(port.patch_file_header(&frame.data()?).with_context(ctx)?),
			cmd::SEND_TABLES => {
				port.send_tables_replaced += 1;
				Some(target.reference.send_tables.clone())
			}
			cmd::CLASS_INFO => {
				port.class_infos_replaced += 1;
				Some(target.reference.class_info.clone())
			}
			cmd::STRING_TABLES => Some(port.rewrite_snapshot(&frame.data()?).with_context(ctx)?),
			cmd::PACKET | cmd::SIGNON_PACKET | cmd::FULL_PACKET => {
				Some(port.port_packet_frame(frame, history.as_mut()).with_context(ctx)?)
			}
			_ => None,
		};
		match rewritten {
			Some(payload) => writer.write(Some(frame), frame.cmd, frame.compressed, frame.tick, &payload)?,
			None => writer.copy(frame)?,
		}
	}

	progress::emit(on_progress, "port14089", total_frames, total_frames);
	writer.write_tail(src.tail)?;
	let (out, bytes_out) = writer.finish()?;
	let report = port.finish(bytes_out)?;
	Ok((out, report))
}

pub fn check_output(src: &Demo<'_>, out: &Demo<'_>) -> Result<()> {
	let patch = read_patch_version(out)?;
	ensure!(
		patch as u32 == TARGET_PATCH,
		"output header has patch version {}",
		crate::demo::format_patch(patch)
	);

	let target = TargetBundle::load()?;
	let out_st = out.first(cmd::SEND_TABLES).context("output lacks DEM_SendTables")?;
	let out_ci = out.first(cmd::CLASS_INFO).context("output lacks DEM_ClassInfo")?;
	ensure!(
		out_st.data()?.as_ref() == target.reference.send_tables.as_slice(),
		"output DEM_SendTables does not match embedded 14089 reference"
	);
	ensure!(
		out_ci.data()?.as_ref() == target.reference.class_info.as_slice(),
		"output DEM_ClassInfo does not match embedded 14089 reference"
	);

	let mut out_iter = out.frames.iter();
	for src_frame in &src.frames {
		if is_animation_frame(src_frame.cmd) {
			continue;
		}
		let out_frame = loop {
			let candidate = out_iter.next().context("output ended early")?;
			if !is_animation_frame(candidate.cmd) {
				break candidate;
			}
		};
		ensure!(
			(src_frame.cmd, src_frame.tick) == (out_frame.cmd, out_frame.tick),
			"frame {} changed kind or tick",
			src_frame.index
		);
	}

	let schema = Schema::from_demo(out)?;
	let named = NamedSchema::from_schema(&schema)?;
	let mut verifier = OutputVerifier::new(&schema, &named, REMOVED_CLASSES, target.weapon_model_map);
	let mut live_classes = EntityClasses::default();

	for frame in out.frames.iter().filter(|f| packet::carries_messages(f.cmd)) {
		let is_full_packet = frame.cmd == cmd::FULL_PACKET;
		let stream = packet::messages(frame)?;
		for message in &stream.messages {
			if message.msg_type != msg::SVC_PACKET_ENTITIES {
				continue;
			}
			let mut state = if is_full_packet {
				live_classes.clone()
			} else {
				std::mem::take(&mut live_classes)
			};
			let decoded = decode_packet_entities(&schema, &mut state, &message.payload)?;
			let expected_serialized = codec::serialized_entities(&decoded.entries, &decoded.field_bits);
			let actual_serialized = pb::get_bytes(&message.payload, PE_SERIALIZED_ENTITIES)?.unwrap_or_default();
			ensure!(
				actual_serialized == expected_serialized.as_slice(),
				"tick {}: serialized_entities does not match entity_data",
				frame.tick_i32()
			);
			verifier
				.verify_entries(&decoded.entries, &state)
				.with_context(|| format!("tick {}", frame.tick_i32()))?;
			if !is_full_packet {
				live_classes = state;
			}
		}
	}
	Ok(())
}
