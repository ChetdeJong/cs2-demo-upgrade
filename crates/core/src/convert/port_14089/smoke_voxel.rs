use crate::codec::{Bits, FieldValue, Path, Schema, Value};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::schema_map::{FastMap, NamedSchema};
use anyhow::{Context, Result, bail, ensure};

const SMOKE_PROJECTILE_CLASS_NAME: &str = "CSmokeGrenadeProjectile";

// Voxel decoder at patch 1.39.6.4 switched from 16-byte world-space float entries to 8-byte grid-space (u8 x, u8 y, u8 z, u8 pad, f32 w)
const VOXEL_FORMAT_PATCH: i32 = 13964;

// From C_SmokeGrenadeProjectile in client.dll: 32x32x32 voxel grid with 20 Hammer units per cell
// (inv scale = 1/20 = 0.05) centered at (16, 16, 16) on m_vSmokeDetonationPos.
// Chunk wire layout: [seq: u16, len: u16] + payload [frame_type: u8, flags: u8, count: u8, entries...].
const VOXEL_GRID_INV_SCALE: f32 = 0.05;
const VOXEL_GRID_CENTER: f32 = 16.0;
const CHUNK_HEADER_LEN: usize = 4;
const PAYLOAD_HEADER_LEN: usize = 2;
const FLAG_HAS_VOXEL_LIST: u8 = 1;
const OLD_ENTRY_BYTES: usize = 16;
const NEW_ENTRY_BYTES: usize = 8;

#[derive(Clone, Copy)]
struct SmokePaths {
	class_id: u32,
	detonation_pos: Path,
	voxel_frame_data: Path,
	voxel_frame_data_size: Path,
}

#[derive(Default)]
struct SmokeState {
	origin: [f32; 3],
	src_bytes: Vec<u8>,
	src_data_size: i32,
	out_bytes: Vec<u8>,
}

pub(super) struct SmokeVoxelTranscoder<'a> {
	target_schema: &'a Schema,
	paths: Option<SmokePaths>,
	live: FastMap<i32, SmokeState>,
}

impl<'a> SmokeVoxelTranscoder<'a> {
	pub(super) fn new(source_patch: i32, target_schema: &'a Schema, target_named: &NamedSchema) -> Result<Self> {
		let paths = if source_patch < VOXEL_FORMAT_PATCH {
			let class_id = target_named
				.class_id(SMOKE_PROJECTILE_CLASS_NAME)
				.context("14089 target schema lacks CSmokeGrenadeProjectile")?;
			let req = |field: &str| {
				target_named
					.find_path(class_id, &[field])
					.with_context(|| format!("14089 target schema lacks {SMOKE_PROJECTILE_CLASS_NAME}.{field}"))
			};
			Some(SmokePaths {
				class_id,
				detonation_pos: req("m_vSmokeDetonationPos")?,
				voxel_frame_data: req("m_VoxelFrameData")?,
				voxel_frame_data_size: req("m_nVoxelFrameDataSize")?,
			})
		} else {
			None
		};
		Ok(Self {
			target_schema,
			paths,
			live: FastMap::default(),
		})
	}

	pub(super) fn on_delete(&mut self, entity_index: i32, is_full_packet: bool) {
		if self.paths.is_some() && !is_full_packet {
			self.live.remove(&entity_index);
		}
	}

	pub(super) fn apply_to_entity(
		&mut self,
		entity_index: i32,
		target_class: u32,
		fields: &mut Vec<FieldValue>,
		is_create: bool,
		is_full_packet: bool,
	) -> Result<()> {
		let Some(p) = self.paths else {
			return Ok(());
		};
		if target_class != p.class_id {
			return Ok(());
		}

		let voxel_prefix = p.voxel_frame_data.as_slice();
		let mut incoming_origin: Option<[f32; 3]> = None;
		let mut incoming_len: Option<usize> = None;
		let mut incoming_data_size: Option<i32> = None;
		let mut incoming_elems: Vec<(usize, u8)> = Vec::new();

		for fv in fields.iter() {
			match fv.path {
				path if path == p.detonation_pos => {
					incoming_origin = Some(decode_vec3(self.target_schema, p.class_id, &path, &fv.value)?);
				}
				path if path == p.voxel_frame_data_size => {
					incoming_data_size = Some(field_ops::read_zigzag32(&fv.value)?);
				}
				path if path == p.voxel_frame_data => {
					incoming_len = Some(field_ops::read_varint(&fv.value, 5) as usize);
				}
				path => {
					if let Some(&[idx]) = path.as_slice().strip_prefix(voxel_prefix) {
						ensure!(idx >= 0, "negative m_VoxelFrameData index {idx}");
						let byte = field_ops::read_varint(&fv.value, 5);
						ensure!(byte <= u64::from(u8::MAX), "m_VoxelFrameData byte out of range: {byte}");
						incoming_elems.push((idx as usize, byte as u8));
					}
				}
			}
		}

		let touched_voxel = incoming_len.is_some() || !incoming_elems.is_empty() || incoming_data_size.is_some();

		let mut checkpoint_state;
		let state = if is_full_packet {
			if !touched_voxel {
				return Ok(());
			}
			checkpoint_state = SmokeState {
				origin: self.live.get(&entity_index).map_or([0.0; 3], |s| s.origin),
				..Default::default()
			};
			&mut checkpoint_state
		} else {
			let entry = self.live.entry(entity_index).or_default();
			if is_create {
				*entry = SmokeState::default();
			}
			entry
		};

		if let Some(origin) = incoming_origin {
			state.origin = origin;
		}
		if let Some(len) = incoming_len {
			state.src_bytes.resize(len, 0);
		}
		for (idx, byte) in incoming_elems {
			if idx >= state.src_bytes.len() {
				state.src_bytes.resize(idx + 1, 0);
			}
			state.src_bytes[idx] = byte;
		}
		if let Some(size) = incoming_data_size {
			state.src_data_size = size;
		}

		if !touched_voxel {
			return Ok(());
		}

		let active_len = usize::try_from(state.src_data_size)
			.ok()
			.filter(|&n| n > 0 && n <= state.src_bytes.len())
			.unwrap_or(state.src_bytes.len());
		let new_out = transcode_voxel_stream(&state.src_bytes[..active_len], state.origin)?;
		let prev_out = (!is_create && !is_full_packet).then_some(state.out_bytes.as_slice());
		let emit_size = incoming_data_size.is_some() || (!is_full_packet && state.src_data_size > 0);
		rewrite_voxel_fields(fields, p, &new_out, prev_out, emit_size);
		if !is_full_packet {
			state.out_bytes = new_out;
		}
		Ok(())
	}
}

fn decode_vec3(schema: &Schema, class_id: u32, path: &Path, bits: &Bits) -> Result<[f32; 3]> {
	match field_ops::decode_value(schema, class_id, path, bits)? {
		Value::Vec3(v) => Ok(v),
		other => bail!("expected Vec3 for {SMOKE_PROJECTILE_CLASS_NAME} {path:?}, got {other:?}"),
	}
}

fn transcode_voxel_stream(src: &[u8], origin: [f32; 3]) -> Result<Vec<u8>> {
	let mut out = Vec::with_capacity(src.len());
	let mut pos = 0usize;
	while pos < src.len() {
		if pos + CHUNK_HEADER_LEN > src.len() {
			out.extend_from_slice(&src[pos..]);
			break;
		}
		let seq = u16::from_le_bytes([src[pos], src[pos + 1]]);
		let chunk_len = usize::from(u16::from_le_bytes([src[pos + 2], src[pos + 3]]));
		let payload_start = pos + CHUNK_HEADER_LEN;
		let payload_end = payload_start.saturating_add(chunk_len);
		ensure!(
			payload_end <= src.len(),
			"smoke voxel chunk seq {seq} len {chunk_len} overruns buffer ({} bytes)",
			src.len()
		);
		let payload = &src[payload_start..payload_end];

		if payload.len() >= PAYLOAD_HEADER_LEN && (payload[1] & FLAG_HAS_VOXEL_LIST) != 0 {
			ensure!(
				payload.len() > PAYLOAD_HEADER_LEN,
				"smoke voxel chunk seq {seq} missing entry count"
			);
			let count = usize::from(payload[2]);
			let entries_start = PAYLOAD_HEADER_LEN + 1;
			let entries_end = entries_start + count * OLD_ENTRY_BYTES;
			ensure!(
				entries_end <= payload.len(),
				"smoke voxel chunk seq {seq} count {count} overruns chunk ({} bytes)",
				payload.len()
			);
			let new_chunk_len = chunk_len - count * (OLD_ENTRY_BYTES - NEW_ENTRY_BYTES);
			out.extend_from_slice(&seq.to_le_bytes());
			out.extend_from_slice(&(new_chunk_len as u16).to_le_bytes());
			out.extend_from_slice(&payload[..entries_start]);
			for entry in payload[entries_start..entries_end].as_chunks::<OLD_ENTRY_BYTES>().0 {
				let grid: [u8; 3] = std::array::from_fn(|axis| {
					let world = f32::from_le_bytes(entry[axis * 4..axis * 4 + 4].try_into().unwrap());
					((world - origin[axis]) * VOXEL_GRID_INV_SCALE + VOXEL_GRID_CENTER) as i64 as u8
				});
				out.extend_from_slice(&[grid[0], grid[1], grid[2], 0]);
				out.extend_from_slice(&entry[12..16]);
			}
			out.extend_from_slice(&payload[entries_end..]);
		} else {
			out.extend_from_slice(&src[pos..payload_end]);
		}

		pos = payload_end;
	}
	Ok(out)
}

fn rewrite_voxel_fields(
	fields: &mut Vec<FieldValue>,
	p: SmokePaths,
	new_out: &[u8],
	prev_out: Option<&[u8]>,
	emit_size: bool,
) {
	let voxel_root = p.voxel_frame_data.as_slice()[0];
	fields.retain(|f| f.path.as_slice().first() != Some(&voxel_root));

	let mut additions = Vec::new();
	if prev_out.is_none_or(|prev| prev.len() != new_out.len()) {
		additions.push(FieldValue {
			path: p.voxel_frame_data,
			value: Bits::varint(new_out.len() as u64),
		});
	}
	for (idx, &byte) in new_out.iter().enumerate() {
		if prev_out.is_none_or(|prev| prev.get(idx) != Some(&byte)) {
			additions.push(FieldValue {
				path: Path::from_slice(&[voxel_root, idx as i32]),
				value: Bits::varint(u64::from(byte)),
			});
		}
	}
	if emit_size {
		additions.push(FieldValue {
			path: p.voxel_frame_data_size,
			value: Bits::zigzag(new_out.len() as i32),
		});
	}
	FieldEditor::new(fields).upsert_all(additions);
}
