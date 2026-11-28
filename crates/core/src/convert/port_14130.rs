use crate::assets;
use crate::codec::{self, Bits, Command, EntityClasses, FieldValue, Path, Schema};
use crate::convert::common::get_or_init_once;
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::pipeline::{Stage, StageAction, StreamFrame};
use crate::convert::resource;
use crate::convert::schema_map::{FastMap, NamedSchema};
use crate::convert::string_tables::{BaselineEvent, BaselineObserver};
use crate::demo::packet::{self, field, msg};
use crate::demo::{NetMessage, cmd, netmsg, pb};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

pub(crate) const SOURCE_LAST: i32 = 14129;
const TARGET_PATCH: u32 = 14130;

#[derive(Default, Debug)]
pub struct Report {
	pub frames: usize,
	pub models_replaced: u64,
	pub models_injected: u64,
}

fn phase2_to_plain_map() -> Result<&'static HashMap<u64, u64>> {
	static MAP: OnceLock<Result<HashMap<u64, u64>, String>> = OnceLock::new();
	get_or_init_once(&MAP, || {
		Ok(assets::phase2_weapons_14089()?
			.into_iter()
			.map(|stem| {
				(
					resource::resource_id(&format!("phase2/weapons/models/{stem}_ag2.vmdl")),
					resource::resource_id(&format!("weapons/models/{stem}.vmdl")),
				)
			})
			.collect())
	})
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

pub(crate) struct Port14130<'a> {
	schema: &'a Schema,
	models: ModelFieldCache<'a>,
	phase2_to_plain: &'static HashMap<u64, u64>,
	inherited: InheritedModels,
	live_classes: EntityClasses,
	headers_patched: usize,
	server_infos_patched: usize,
	report: Report,
}

impl<'a> Port14130<'a> {
	pub(crate) fn new(schema: &'a Schema, named: &'a NamedSchema) -> Result<Self> {
		Ok(Self {
			schema,
			models: ModelFieldCache::new(named),
			phase2_to_plain: phase2_to_plain_map()?,
			inherited: InheritedModels::default(),
			live_classes: EntityClasses::default(),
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

	fn port_packet_frame(&mut self, frame: &StreamFrame<'_>) -> Result<Option<Vec<u8>>> {
		let frame_cmd = frame.cmd();
		let is_full_packet = frame_cmd == cmd::FULL_PACKET;
		let data = frame.data()?;
		let mut stream = netmsg::split(packet::stream(frame_cmd, &data)?)?;
		let mut changed = false;

		for message in &mut stream.messages {
			if !is_full_packet {
				self.inherited
					.observe(message, self.schema, &mut self.models, self.phase2_to_plain)?;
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
			Ok(Some(packet::with_stream(frame_cmd, &data, &netmsg::join(&stream))?))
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
	fn process(&mut self, frame: &mut StreamFrame<'_>) -> Result<StageAction> {
		self.report.frames += 1;
		let frame_cmd = frame.cmd();
		if frame_cmd == cmd::FILE_HEADER {
			Ok(StageAction::Replace(self.patch_file_header(&frame.data()?)?))
		} else if packet::carries_messages(frame_cmd) {
			match self.port_packet_frame(frame)? {
				Some(bytes) => Ok(StageAction::Replace(bytes)),
				None => Ok(StageAction::Pass),
			}
		} else {
			Ok(StageAction::Pass)
		}
	}
}
