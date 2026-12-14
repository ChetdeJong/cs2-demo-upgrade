use crate::assets;
use crate::codec::{self, Bits, Command, DecodeScratch, EntityClasses, Path, Schema};
use crate::convert::bench::{StageTimings, Timer};
use crate::convert::common::get_or_init_once;
use crate::convert::field_ops;
use crate::convert::manifest;
use crate::convert::pipeline::{Stage, StageAction, StreamFrame};
use crate::convert::resource;
use crate::convert::schema_map::NamedSchema;
use crate::convert::string_tables::{self, BaselineDecision, BaselineRewriter};
use crate::demo::packet::{self, field, msg};
use crate::demo::{NetMessage, cmd, netmsg, pb};
use anyhow::{Context, Result, ensure};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

pub(crate) const SOURCE_LAST: i32 = 14129;
const TARGET_PATCH: u32 = 14130;

#[derive(Default, Debug)]
pub struct Report {
	pub frames: usize,
	pub models_replaced: u64,
}

struct Phase2Maps {
	ids: HashMap<u64, u64>,
	paths: HashMap<u64, String>,
}

fn phase2_maps() -> Result<&'static Phase2Maps> {
	static MAPS: OnceLock<Result<Phase2Maps, String>> = OnceLock::new();
	get_or_init_once(&MAPS, || {
		let mut ids = HashMap::new();
		let mut paths = HashMap::new();
		for stem in assets::phase2_weapons_14089()? {
			let old_path = format!("phase2/weapons/models/{stem}_ag2.vmdl");
			let new_path = format!("weapons/models/{stem}.vmdl");
			let old_id = resource::resource_id(&old_path);
			ids.insert(old_id, resource::resource_id(&new_path));
			paths.insert(old_id, new_path);
		}
		Ok(Phase2Maps { ids, paths })
	})
}

struct ModelFieldCache<'a> {
	named: &'a NamedSchema,
	// Dense cache indexed by `class_id`: `None` = uncomputed, `Some(path_opt)` = resolved `m_hModel` path.
	#[allow(clippy::option_option)]
	by_class: Vec<Option<Option<Path>>>,
}

impl<'a> ModelFieldCache<'a> {
	fn new(named: &'a NamedSchema, class_count: usize) -> Self {
		Self {
			named,
			by_class: vec![None; class_count],
		}
	}

	#[inline]
	fn model_path(&mut self, class_id: u32) -> Option<Path> {
		let idx = class_id as usize;
		if idx >= self.by_class.len() {
			self.by_class.resize(idx + 1, None);
		}
		if let Some(cached) = self.by_class[idx] {
			return cached;
		}
		let path = self.named.find_path(
			class_id,
			&["CBodyComponent", "m_skeletonInstance.m_modelState/m_hModel"],
		);
		self.by_class[idx] = Some(path);
		path
	}
}

pub(crate) struct Port14130<'a> {
	schema: &'a Schema,
	models: ModelFieldCache<'a>,
	phase2: &'static Phase2Maps,
	baselines: BaselineRewriter,
	live_classes: EntityClasses,
	decode_scratch: DecodeScratch,
	headers_patched: usize,
	server_infos_patched: usize,
	report: Report,
}

impl<'a> Port14130<'a> {
	pub(crate) fn new(schema: &'a Schema, named: &'a NamedSchema) -> Result<Self> {
		Ok(Self {
			schema,
			models: ModelFieldCache::new(named, schema.classes.len()),
			phase2: phase2_maps()?,
			baselines: BaselineRewriter::default(),
			live_classes: EntityClasses::default(),
			decode_scratch: DecodeScratch::default(),
			headers_patched: 0,
			server_infos_patched: 0,
			report: Report::default(),
		})
	}

	fn patch_file_header(&mut self, data: &[u8]) -> Result<Vec<u8>> {
		let (patched, replaced) = pb::set_varint(data, field::FILE_HEADER_PATCH_VERSION, u64::from(TARGET_PATCH))?;
		ensure!(replaced == 1, "DEM_FileHeader has {replaced} patch_version fields");
		self.headers_patched += 1;
		Ok(patched)
	}

	// Creates inherit `m_hModel` from the baseline, so a `phase2` model there would reach every create that omits it.
	fn rewrite_baseline(&mut self, key: &[u8], data: &[u8]) -> Result<BaselineDecision> {
		let (class_id, _) = string_tables::parse_baseline_key(key)?;
		let keep = || BaselineDecision::Replace {
			key: key.to_vec(),
			data: data.to_vec(),
		};
		let Some(model_path) = self.models.model_path(class_id) else {
			return Ok(keep());
		};
		let (mut fields, _) = codec::decode_fields(self.schema, class_id, data)?;
		let Some(fv) = fields.iter_mut().find(|f| f.path == model_path) else {
			return Ok(keep());
		};
		let Some(&plain_id) = self.phase2.ids.get(&field_ops::read_resource_id(&fv.value)) else {
			return Ok(keep());
		};
		fv.value = Bits::varint(plain_id);
		self.report.models_replaced += 1;
		Ok(BaselineDecision::Replace {
			key: key.to_vec(),
			data: codec::encode_fields(&fields, None)?,
		})
	}

	fn rewrite_snapshot(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
		string_tables::rewrite_snapshot(bytes, false, &[], |k, v| self.rewrite_baseline(k, v))
	}

	fn edit_manifest_path(&self, path: &str) -> manifest::Edit {
		let id = resource::resource_id(path.strip_suffix("_c").unwrap_or(path));
		match self.phase2.paths.get(&id) {
			Some(plain) => manifest::Edit::Rename(plain.clone()),
			None => manifest::Edit::Keep,
		}
	}

	fn port_packet_frame(
		&mut self,
		frame: &mut StreamFrame<'_>,
		timings: &mut StageTimings,
	) -> Result<Option<Vec<u8>>> {
		let frame_cmd = frame.cmd();
		let is_full_packet = frame_cmd == cmd::FULL_PACKET;
		let t_dec = Timer::start();
		let mut data = Cow::Borrowed(frame.data()?);
		timings.add_decompress(t_dec);
		if is_full_packet && let Some(snapshot) = pb::get_bytes(&data, field::FULL_PACKET_STRING_TABLE)? {
			let patched = self.rewrite_snapshot(snapshot)?;
			if patched != snapshot {
				data = Cow::Owned(pb::set_bytes(&data, field::FULL_PACKET_STRING_TABLE, &patched)?.0);
			}
		}
		let t_split = Timer::start();
		let mut stream = netmsg::split(packet::stream(frame_cmd, &data)?)?;
		timings.add_packet_split(t_split);
		let mut changed = false;

		for message in &mut stream.messages {
			match message.msg_type {
				msg::SVC_SERVER_INFO => {
					let (patched, replaced) =
						pb::set_varint(&message.payload, field::SERVER_INFO_PROTOCOL, u64::from(TARGET_PATCH))?;
					ensure!(replaced == 1, "svc_ServerInfo has {replaced} protocol fields");
					let patched = manifest::rewrite_field(&patched, field::SERVER_INFO_GAME_SESSION_MANIFEST, |p| {
						self.edit_manifest_path(p)
					})?
					.unwrap_or(patched);
					message.payload = patched.into();
					self.server_infos_patched += 1;
					changed = true;
				}
				msg_type if manifest::field_for(msg_type).is_some() => {
					let tag = manifest::field_for(msg_type).unwrap();
					if let Some(patched) =
						manifest::rewrite_field(&message.payload, tag, |p| self.edit_manifest_path(p))?
					{
						message.payload = patched.into();
						changed = true;
					}
				}
				msg::SVC_CLEAR_ALL_STRING_TABLES | msg::SVC_CREATE_STRING_TABLE | msg::SVC_UPDATE_STRING_TABLE
					if !is_full_packet =>
				{
					let mut baselines = std::mem::take(&mut self.baselines);
					let result = baselines.rewrite_message(message, false, &[], |k, v| self.rewrite_baseline(k, v));
					self.baselines = baselines;
					if let Some(patched) = result? {
						message.payload = patched.into();
						changed = true;
					}
				}
				msg::SVC_PACKET_ENTITIES => {
					if let Some(patched) = self.port_entity_message(message, is_full_packet, timings)? {
						message.payload = patched.into();
						changed = true;
					}
				}
				_ => {}
			}
		}

		if changed {
			let t_join = Timer::start();
			let out = packet::with_stream(frame_cmd, &data, &netmsg::join(&stream))?;
			timings.add_packet_join(t_join);
			Ok(Some(out))
		} else if let Cow::Owned(out) = data {
			Ok(Some(out))
		} else {
			Ok(None)
		}
	}

	fn port_entity_message(
		&mut self,
		message: &NetMessage,
		is_full_packet: bool,
		timings: &mut StageTimings,
	) -> Result<Option<Vec<u8>>> {
		// Checkpoints decode against live entity classes without mutating them.
		let mut state = if is_full_packet {
			self.live_classes.clone()
		} else {
			std::mem::take(&mut self.live_classes)
		};
		let t_edec = Timer::start();
		let mut decoded = field_ops::decode_packet_entities_cached(
			self.schema,
			&mut state,
			&message.payload,
			&mut self.decode_scratch,
		)?;
		timings.add_entity_decode(t_edec);

		let t_map = Timer::start();
		let mut touched = false;
		for entry in &mut decoded.entries {
			let (class_id, fields) = match &mut entry.command {
				Command::Create { class_id, fields, .. } => (*class_id, fields),
				Command::Update { fields, .. } => (
					state
						.get(entry.index)
						.with_context(|| format!("update of entity {}, which is not live", entry.index))?,
					fields,
				),
				_ => continue,
			};

			let Some(model_path) = self.models.model_path(class_id) else {
				continue;
			};
			if let Ok(idx) = fields.binary_search_by(|f| f.path.as_slice().cmp(model_path.as_slice())) {
				let fv = &mut fields[idx];
				if let Some(&plain_id) = self.phase2.ids.get(&field_ops::read_resource_id(&fv.value)) {
					fv.value = Bits::varint(plain_id);
					touched = true;
					self.report.models_replaced += 1;
				}
			}
		}

		if !is_full_packet {
			self.live_classes = state;
		}
		timings.add_schema_map(t_map);
		if !touched {
			return Ok(None);
		}

		let t_eenc = Timer::start();
		let (encoded, field_bits) = codec::encode_message_entities(
			self.schema,
			&message.payload,
			&decoded.entries,
			false,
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
		timings.add_entity_encode(t_eenc);
		Ok(Some(patched))
	}

	pub(crate) fn finish(self) -> Result<Report> {
		ensure!(
			self.headers_patched == 1,
			"expected one DEM_FileHeader, patched {}",
			self.headers_patched
		);
		ensure!(self.server_infos_patched >= 1, "no svc_ServerInfo found to patch");
		Ok(self.report)
	}
}

impl Stage for Port14130<'_> {
	fn process(&mut self, frame: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<StageAction> {
		self.report.frames += 1;
		let frame_cmd = frame.cmd();
		if frame_cmd == cmd::FILE_HEADER {
			Ok(StageAction::Replace(self.patch_file_header(frame.data()?)?))
		} else if frame_cmd == cmd::STRING_TABLES {
			Ok(StageAction::Replace(self.rewrite_snapshot(frame.data()?)?))
		} else if frame_cmd == cmd::SPAWN_GROUPS {
			match manifest::rewrite_spawn_groups(frame.data()?, |p| self.edit_manifest_path(p))? {
				Some(bytes) => Ok(StageAction::Replace(bytes)),
				None => Ok(StageAction::Pass),
			}
		} else if packet::carries_messages(frame_cmd) {
			match self.port_packet_frame(frame, timings)? {
				Some(bytes) => Ok(StageAction::Replace(bytes)),
				None => Ok(StageAction::Pass),
			}
		} else {
			Ok(StageAction::Pass)
		}
	}
}
