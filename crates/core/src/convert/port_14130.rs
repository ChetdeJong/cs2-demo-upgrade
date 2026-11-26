use crate::assets;
use crate::codec::{self, Bits, Command, EntityClasses, Entry, FieldValue, Path, Schema};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::progress::{self, Progress};
use crate::convert::resource;
use crate::convert::schema_map::{FastMap, NamedSchema};
use crate::convert::string_tables::{BaselineEvent, BaselineObserver};
use crate::demo::packet::{self, field, msg};
use crate::demo::{self, Demo, DemoWriter, Frame, NetMessage, cmd, netmsg, pb};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap};
use std::io::{Seek, Write};

pub const SOURCE_FIRST: i32 = 14089;
pub const SOURCE_LAST: i32 = 14129;
pub const TARGET_PATCH: u32 = 14130;

#[derive(Default, Debug)]
pub struct Report {
	pub patch_from: i32,
	pub frames: usize,
	pub bytes_out: u64,
	pub models_replaced: u64,
	pub models_injected: u64,
}

fn phase2_to_plain_map() -> Result<HashMap<u64, u64>> {
	Ok(assets::phase2_weapons_14089()?
		.into_iter()
		.map(|stem| {
			(
				resource::resource_id(&format!("phase2/weapons/models/{stem}_ag2.vmdl")),
				resource::resource_id(&format!("weapons/models/{stem}.vmdl")),
			)
		})
		.collect())
}

struct ModelFieldCache<'a> {
	named: &'a NamedSchema,
	cache: FastMap<(u32, Path), bool>,
}

impl<'a> ModelFieldCache<'a> {
	fn new(named: &'a NamedSchema) -> Self {
		Self {
			named,
			cache: FastMap::default(),
		}
	}

	fn is_model(&mut self, class_id: u32, path: &Path) -> bool {
		let named = self.named;
		*self
			.cache
			.entry((class_id, *path))
			.or_insert_with(|| named.describe_path(class_id, path).ends_with("m_modelState/m_hModel"))
	}
}

// Tracks classes whose active `instancebaseline` holds a `phase2` weapon model,
// storing the plain model `FieldValue` to inject on creates that omit `m_hModel`.
#[derive(Default)]
struct InheritedModels {
	observer: BaselineObserver,
	fields: BTreeMap<u32, FieldValue>,
}

impl InheritedModels {
	fn observe(
		&mut self,
		message: &NetMessage,
		schema: &Schema,
		models: &mut ModelFieldCache<'_>,
		phase2_to_plain: &HashMap<u64, u64>,
	) -> Result<()> {
		self.observer.observe_message(message, |event| match event {
			BaselineEvent::Cleared => {
				self.fields.clear();
				Ok(())
			}
			BaselineEvent::Entry { key, data } => {
				// Skip alternate baselines (`<class>:<alt>`); creates inherit the default `<class>` baseline.
				let Some(class_id) = std::str::from_utf8(key).ok().and_then(|s| s.parse::<u32>().ok()) else {
					return Ok(());
				};
				let (fields, _) = codec::decode_fields(schema, class_id, data)?;
				let plain = fields
					.iter()
					.find(|f| models.is_model(class_id, &f.path))
					.and_then(|f| {
						phase2_to_plain
							.get(&field_ops::read_resource_id(&f.value))
							.map(|&plain_id| FieldValue {
								path: f.path,
								value: Bits::varint(plain_id),
							})
					});
				match plain {
					Some(fv) => {
						self.fields.insert(class_id, fv);
					}
					None => {
						self.fields.remove(&class_id);
					}
				}
				Ok(())
			}
		})
	}
}

struct Port14130<'a> {
	schema: &'a Schema,
	models: ModelFieldCache<'a>,
	phase2_to_plain: HashMap<u64, u64>,
	inherited: InheritedModels,
	live_classes: EntityClasses,
	headers_patched: usize,
	server_infos_patched: usize,
	report: Report,
}

impl<'a> Port14130<'a> {
	fn new(
		schema: &'a Schema,
		named: &'a NamedSchema,
		phase2_to_plain: HashMap<u64, u64>,
		patch_from: i32,
		total_frames: usize,
	) -> Self {
		Self {
			schema,
			models: ModelFieldCache::new(named),
			phase2_to_plain,
			inherited: InheritedModels::default(),
			live_classes: EntityClasses::default(),
			headers_patched: 0,
			server_infos_patched: 0,
			report: Report {
				patch_from,
				frames: total_frames,
				..Default::default()
			},
		}
	}

	fn patch_file_header(&mut self, data: &[u8]) -> Result<Vec<u8>> {
		let (patched, replaced) = pb::set_varint(data, field::FILE_HEADER_PATCH_VERSION, u64::from(TARGET_PATCH))?;
		ensure!(replaced == 1, "DEM_FileHeader has {replaced} patch_version fields");
		self.headers_patched += 1;
		Ok(patched)
	}

	fn port_packet_frame(&mut self, frame: &Frame<'_>) -> Result<Option<Vec<u8>>> {
		let is_full_packet = frame.cmd == cmd::FULL_PACKET;
		let data = frame.data()?;
		let mut stream = netmsg::split(packet::stream(frame.cmd, &data)?)?;
		let mut changed = false;

		for message in &mut stream.messages {
			if !is_full_packet {
				self.inherited
					.observe(message, self.schema, &mut self.models, &self.phase2_to_plain)?;
			}
			match message.msg_type {
				msg::SVC_SERVER_INFO => {
					let (patched, replaced) =
						pb::set_varint(&message.payload, field::SERVER_INFO_PROTOCOL, u64::from(TARGET_PATCH))?;
					ensure!(replaced == 1, "svc_ServerInfo has {replaced} protocol fields");
					message.payload = patched.into();
					self.server_infos_patched += 1;
					changed = true;
				}
				msg::SVC_PACKET_ENTITIES => {
					if let Some(patched) = self.port_entity_message(message, is_full_packet)? {
						message.payload = patched.into();
						changed = true;
					}
				}
				_ => {}
			}
		}

		if changed {
			Ok(Some(packet::with_stream(frame.cmd, &data, &netmsg::join(&stream))?))
		} else {
			Ok(None)
		}
	}

	fn port_entity_message(&mut self, message: &NetMessage, is_full_packet: bool) -> Result<Option<Vec<u8>>> {
		let has_pvs =
			pb::get_varint(&message.payload, field::PACKET_ENTITIES_HAS_PVS_VIS_BITS)?.map_or(0, pb::int32) != 0;

		// Checkpoints decode against live entity classes without mutating them.
		let mut state = if is_full_packet {
			self.live_classes.clone()
		} else {
			std::mem::take(&mut self.live_classes)
		};
		let mut decoded = field_ops::decode_packet_entities(self.schema, &mut state, &message.payload)?;

		let mut touched = false;
		for entry in &mut decoded.entries {
			let (class_id, fields, is_create) = match &mut entry.command {
				Command::Create { class_id, fields, .. } => (*class_id, fields, true),
				Command::Update { fields, .. } => (
					state
						.get(entry.index)
						.with_context(|| format!("update of entity {}, which is not live", entry.index))?,
					fields,
					false,
				),
				_ => continue,
			};

			let mut has_model = false;
			for fv in fields.iter_mut() {
				if self.models.is_model(class_id, &fv.path) {
					has_model = true;
					if let Some(&plain_id) = self.phase2_to_plain.get(&field_ops::read_resource_id(&fv.value)) {
						fv.value = Bits::varint(plain_id);
						touched = true;
						self.report.models_replaced += 1;
					}
				}
			}
			if is_create
				&& !has_model
				&& let Some(plain) = self.inherited.fields.get(&class_id)
			{
				FieldEditor::new(fields).upsert(plain.path, plain.value.clone());
				touched = true;
				self.report.models_injected += 1;
			}
		}

		if !is_full_packet {
			self.live_classes = state;
		}
		if !touched {
			return Ok(None);
		}

		let (encoded, field_bits) = codec::encode_message_entities(
			self.schema,
			&message.payload,
			&decoded.entries,
			has_pvs,
			decoded.padding(),
			&decoded.tail,
		)?;
		let serialized = codec::serialized_entities(&decoded.entries, &field_bits);
		let mut edits = [
			pb::Edit::bytes(field::PACKET_ENTITIES_ENTITY_DATA, &encoded),
			pb::Edit::bytes(field::PACKET_ENTITIES_SERIALIZED_ENTITIES, &serialized),
		];
		let patched = pb::set_fields(&message.payload, &mut edits)?;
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
		Ok(Some(patched))
	}

	fn finish(mut self, bytes_out: u64) -> Result<Report> {
		ensure!(
			self.headers_patched == 1,
			"expected one DEM_FileHeader, patched {}",
			self.headers_patched
		);
		ensure!(self.server_infos_patched >= 1, "no svc_ServerInfo found to patch");
		self.report.bytes_out = bytes_out;
		Ok(self.report)
	}
}

pub fn run<W: Write + Seek>(src: &Demo<'_>, out: W, on_progress: &mut dyn FnMut(Progress)) -> Result<(W, Report)> {
	let patch_from = demo::patch_version(src)?;
	ensure!(
		(SOURCE_FIRST..=SOURCE_LAST).contains(&patch_from),
		"demo has patch version {}: {} port only takes {}..={}",
		demo::format_patch(patch_from),
		demo::format_patch(TARGET_PATCH as i32),
		demo::format_patch(SOURCE_FIRST),
		demo::format_patch(SOURCE_LAST)
	);

	let schema = Schema::from_demo(src)?;
	let named = NamedSchema::from_schema(&schema)?;
	let phase2_to_plain = phase2_to_plain_map()?;
	let total_frames = src.frames.len();
	let mut port = Port14130::new(&schema, &named, phase2_to_plain, patch_from, total_frames);
	let mut writer = DemoWriter::new(out, src.file_info_offset, src.spawn_groups_offset)?;

	for frame in &src.frames {
		progress::emit(on_progress, "port14130", frame.index, total_frames);
		let ctx = || frame.describe();
		let rewritten = if frame.cmd == cmd::FILE_HEADER {
			Some(port.patch_file_header(&frame.data()?).with_context(ctx)?)
		} else if packet::carries_messages(frame.cmd) {
			port.port_packet_frame(frame).with_context(ctx)?
		} else {
			None
		};
		match rewritten {
			Some(payload) => writer.write(Some(frame), frame.cmd, frame.compressed, frame.tick, &payload)?,
			None => writer.copy(frame)?,
		}
	}

	progress::emit(on_progress, "port14130", total_frames, total_frames);
	writer.write_tail(src.tail)?;
	let (out, bytes_out) = writer.finish()?;
	let report = port.finish(bytes_out)?;
	Ok((out, report))
}

fn update_class(entry: &Entry, classes: &EntityClasses) -> Option<u32> {
	match entry.command {
		Command::Update { .. } => classes.get(entry.index),
		_ => None,
	}
}

fn non_model_fields_eq(
	class_a: Option<u32>,
	fa: &[FieldValue],
	class_b: Option<u32>,
	fb: &[FieldValue],
	is_model: &mut impl FnMut(u32, &Path) -> bool,
) -> bool {
	let (mut ia, mut ib) = (0, 0);
	loop {
		while ia < fa.len() && class_a.is_some_and(|c| is_model(c, &fa[ia].path)) {
			ia += 1;
		}
		while ib < fb.len() && class_b.is_some_and(|c| is_model(c, &fb[ib].path)) {
			ib += 1;
		}
		match (fa.get(ia), fb.get(ib)) {
			(None, None) => return true,
			(Some(a), Some(b)) if a == b => {
				ia += 1;
				ib += 1;
			}
			_ => return false,
		}
	}
}

fn same_beyond_models(
	a: &Entry,
	class_a: Option<u32>,
	b: &Entry,
	class_b: Option<u32>,
	is_model: &mut impl FnMut(u32, &Path) -> bool,
) -> bool {
	if a.index != b.index {
		return false;
	}
	match (&a.command, &b.command) {
		(
			Command::Create {
				class_id: ca,
				serial: sa,
				unknown: ua,
				fields: fa,
			},
			Command::Create {
				class_id: cb,
				serial: sb,
				unknown: ub,
				fields: fb,
			},
		) => (ca, sa, ua) == (cb, sb, ub) && non_model_fields_eq(Some(*ca), fa, Some(*cb), fb, is_model),
		(
			Command::Update {
				pvs_high_bit: pa,
				fields: fa,
			},
			Command::Update {
				pvs_high_bit: pb,
				fields: fb,
			},
		) => pa == pb && non_model_fields_eq(class_a, fa, class_b, fb, is_model),
		(Command::UpdateNoFields { pvs_high_bit: pa }, Command::UpdateNoFields { pvs_high_bit: pb }) => pa == pb,
		(Command::Leave, Command::Leave) | (Command::Delete, Command::Delete) => true,
		_ => false,
	}
}

fn check_entry(
	before: &Entry,
	class_before: Option<u32>,
	after: &Entry,
	class_after: Option<u32>,
	models: &mut ModelFieldCache<'_>,
	phase2_to_plain: &HashMap<u64, u64>,
	inherited: &InheritedModels,
) -> Result<()> {
	ensure!(
		same_beyond_models(before, class_before, after, class_after, &mut |class, path| {
			models.is_model(class, path)
		}),
		"entity {} changed beyond its model",
		before.index
	);
	let (class_id, fields, is_create) = match &after.command {
		Command::Create { class_id, fields, .. } => (*class_id, fields, true),
		Command::Update { fields, .. } => (
			class_after.with_context(|| format!("update of entity {}, which is not live", after.index))?,
			fields,
			false,
		),
		_ => return Ok(()),
	};
	let mut has_model = false;
	for fv in fields {
		if models.is_model(class_id, &fv.path) {
			has_model = true;
			ensure!(
				!phase2_to_plain.contains_key(&field_ops::read_resource_id(&fv.value)),
				"entity {} still sends a phase2 weapon model",
				after.index
			);
		}
	}
	ensure!(
		!is_create || has_model || !inherited.fields.contains_key(&class_id),
		"create of entity {} inherits a phase2 weapon model",
		after.index
	);
	Ok(())
}

pub fn check_output(src: &Demo<'_>, out: &Demo<'_>) -> Result<()> {
	ensure!(
		src.frames.len() == out.frames.len(),
		"frame count changed: {} -> {}",
		src.frames.len(),
		out.frames.len()
	);
	ensure!(src.tail == out.tail, "demo tail changed");
	for (a, b) in src.frames.iter().zip(&out.frames) {
		ensure!(
			(a.cmd, a.tick, a.compressed) == (b.cmd, b.tick, b.compressed),
			"frame {} changed kind, tick, or compression",
			a.index
		);
	}

	let src_patch = demo::patch_version(src)?;
	let out_patch = demo::patch_version(out)?;
	ensure!(
		out_patch as u32 == TARGET_PATCH,
		"output header has patch version {}",
		demo::format_patch(out_patch)
	);

	// Both demos share the same schema since DEM_SendTables and DEM_ClassInfo stay unchanged.
	let schema = Schema::from_demo(out)?;
	let named = NamedSchema::from_schema(&schema)?;
	let mut models = ModelFieldCache::new(&named);
	let phase2_to_plain = phase2_to_plain_map()?;
	let mut inherited = InheritedModels::default();
	let mut src_classes = EntityClasses::default();
	let mut out_classes = EntityClasses::default();
	let mut headers = 0usize;
	let mut server_infos = 0usize;
	let src_patch_varint = src_patch as i64 as u64;

	for (a, b) in src.frames.iter().zip(&out.frames) {
		if a.cmd == cmd::FILE_HEADER {
			let reset = pb::set_varint(&b.data()?, field::FILE_HEADER_PATCH_VERSION, src_patch_varint)?.0;
			ensure!(
				reset.as_slice() == a.data()?.as_ref(),
				"frame {}: DEM_FileHeader changed beyond patch_version",
				a.index
			);
			headers += 1;
			continue;
		}
		if !packet::carries_messages(a.cmd) {
			ensure!(a.data()? == b.data()?, "frame {} ({}) changed", a.index, a.name());
			continue;
		}

		let is_full_packet = a.cmd == cmd::FULL_PACKET;
		let stream_a = packet::messages(a)?;
		let stream_b = packet::messages(b)?;
		ensure!(
			stream_a.messages.len() == stream_b.messages.len(),
			"frame {}: message count changed",
			a.index
		);

		for (ma, mb) in stream_a.messages.iter().zip(&stream_b.messages) {
			ensure!(ma.msg_type == mb.msg_type, "frame {}: message order changed", a.index);
			if !is_full_packet {
				inherited.observe(mb, &schema, &mut models, &phase2_to_plain)?;
			}
			if ma.msg_type == msg::SVC_SERVER_INFO {
				let proto = pb::get_varint(&mb.payload, field::SERVER_INFO_PROTOCOL)?.map_or(0, pb::int32);
				ensure!(
					proto as u32 == TARGET_PATCH,
					"frame {}: svc_ServerInfo has protocol {}",
					a.index,
					demo::format_patch(proto)
				);
				let reset = pb::set_varint(&mb.payload, field::SERVER_INFO_PROTOCOL, src_patch_varint)?.0;
				ensure!(
					reset.as_slice() == ma.payload.as_ref(),
					"frame {}: svc_ServerInfo changed beyond protocol",
					a.index
				);
				server_infos += 1;
				continue;
			}
			if ma.msg_type != msg::SVC_PACKET_ENTITIES {
				ensure!(
					ma.payload == mb.payload,
					"frame {}: message {} changed",
					a.index,
					ma.msg_type
				);
				continue;
			}

			let mut state_a = if is_full_packet {
				src_classes.clone()
			} else {
				std::mem::take(&mut src_classes)
			};
			let mut state_b = if is_full_packet {
				out_classes.clone()
			} else {
				std::mem::take(&mut out_classes)
			};
			let dec_a = field_ops::decode_packet_entities(&schema, &mut state_a, &ma.payload)
				.with_context(|| format!("frame {} (source)", a.index))?;
			let dec_b = field_ops::decode_packet_entities(&schema, &mut state_b, &mb.payload)
				.with_context(|| format!("frame {} (output)", b.index))?;

			let expected_serialized = codec::serialized_entities(&dec_b.entries, &dec_b.field_bits);
			let actual_serialized =
				pb::get_bytes(&mb.payload, field::PACKET_ENTITIES_SERIALIZED_ENTITIES)?.unwrap_or_default();
			ensure!(
				actual_serialized == expected_serialized.as_slice(),
				"frame {}: serialized_entities does not match entity_data",
				a.index
			);
			ensure!(
				dec_a.entries.len() == dec_b.entries.len(),
				"frame {}: entity entry count changed",
				a.index
			);
			for (ea, eb) in dec_a.entries.iter().zip(&dec_b.entries) {
				check_entry(
					ea,
					update_class(ea, &state_a),
					eb,
					update_class(eb, &state_b),
					&mut models,
					&phase2_to_plain,
					&inherited,
				)
				.with_context(|| format!("frame {}", a.index))?;
			}

			if !is_full_packet {
				src_classes = state_a;
				out_classes = state_b;
			}
		}
	}

	ensure!(headers == 1, "expected one DEM_FileHeader, found {headers}");
	ensure!(server_infos >= 1, "output has no svc_ServerInfo");
	Ok(())
}
