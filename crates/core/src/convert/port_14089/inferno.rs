use crate::codec::{self, Bits, Command, Decoder, EntityClasses, Entry, FieldValue, Path, Schema, Value};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::schema_map::NamedSchema;
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;

const INFERNO_CLASS_NAME: &str = "CInferno";
// `CInferno` array length and Source 2 cell-grid origin constants (`world = (cell - 32) * 512 + offset`).
const MAX_FIRES: usize = 64;
const CELL_SIZE_UNITS: f32 = 512.0;
const CELL_ORIGIN_OFFSET: f32 = 32.0;

#[derive(Clone)]
struct InfernoState {
	cell: [f32; 3],
	offset: [f32; 3],
	fire_delta: [[i32; 3]; MAX_FIRES],
	parent_delta: [[i32; 3]; MAX_FIRES],
	fire_count: usize,
}

impl Default for InfernoState {
	fn default() -> Self {
		Self {
			cell: [0.0; 3],
			offset: [0.0; 3],
			fire_delta: [[0; 3]; MAX_FIRES],
			parent_delta: [[0; 3]; MAX_FIRES],
			fire_count: 0,
		}
	}
}

impl InfernoState {
	fn world_origin(&self) -> [f32; 3] {
		std::array::from_fn(|axis| (self.cell[axis] - CELL_ORIGIN_OFFSET) * CELL_SIZE_UNITS + self.offset[axis])
	}

	fn fire_position(&self, idx: usize) -> [f32; 3] {
		let origin = self.world_origin();
		std::array::from_fn(|axis| origin[axis] + self.fire_delta[idx][axis] as f32)
	}

	fn parent_position(&self, idx: usize) -> [f32; 3] {
		let origin = self.world_origin();
		std::array::from_fn(|axis| origin[axis] + self.parent_delta[idx][axis] as f32)
	}
}

struct FieldDiff {
	origin_changed: bool,
	fire_touched: u64,
	parent_touched: u64,
}

struct InfernoSchema<'a> {
	source_schema: &'a Schema,
	source_class: u32,
	cell_paths: [Path; 3],
	offset_paths: [Path; 3],
	fire_delta_roots: [i32; 3],
	parent_delta_roots: [i32; 3],
	fire_count_path: Path,
	target_fire_pos_root: i32,
	target_parent_pos_root: i32,
}

struct ActiveInferno<'a> {
	schema: InfernoSchema<'a>,
	baseline: InfernoState,
	active: HashMap<i32, InfernoState>,
}

// Converts legacy CInferno relative integer deltas ("m_fire{X,Y,Z}Delta", "m_fireParent{X,Y,Z}Delta") into 14089 world-space "m_firePositions" /
// "m_fireParentPositions" ("VectorWS[64]") when the source schema lacks "m_firePositions".
pub(super) struct InfernoPositionTracker<'a> {
	inner: Option<ActiveInferno<'a>>,
}

impl<'a> InfernoPositionTracker<'a> {
	pub(super) fn new(
		source_schema: &'a Schema,
		source_named: &NamedSchema,
		target_schema: &Schema,
		target_named: &NamedSchema,
	) -> Result<Self> {
		let Some(source_class) = source_named.class_id(INFERNO_CLASS_NAME) else {
			return Ok(Self { inner: None });
		};
		if source_named.find_path(source_class, &["m_firePositions"]).is_some() {
			return Ok(Self { inner: None });
		}
		let Some(fire_x_root) = find_root(source_named, source_class, "m_fireXDelta") else {
			return Ok(Self { inner: None });
		};

		let req_root = |named: &NamedSchema, class: u32, key: &str| {
			find_root(named, class, key).with_context(|| format!("CInferno lacks {key}"))
		};
		let fire_delta_roots = [
			fire_x_root,
			req_root(source_named, source_class, "m_fireYDelta")?,
			req_root(source_named, source_class, "m_fireZDelta")?,
		];
		let parent_delta_roots = [
			req_root(source_named, source_class, "m_fireParentXDelta")?,
			req_root(source_named, source_class, "m_fireParentYDelta")?,
			req_root(source_named, source_class, "m_fireParentZDelta")?,
		];
		let fire_count_path = source_named
			.find_path(source_class, &["m_fireCount"])
			.context("source CInferno lacks m_fireCount")?;

		let origin_path = |axis: &str| {
			let key = format!("m_skeletonInstance.m_vecOrigin/{axis}");
			source_named
				.find_path(source_class, &["CBodyComponent", &key])
				.with_context(|| format!("source CInferno lacks {key}"))
		};
		let cell_paths = [
			origin_path("m_cellX")?,
			origin_path("m_cellY")?,
			origin_path("m_cellZ")?,
		];
		let offset_paths = [origin_path("m_vecX")?, origin_path("m_vecY")?, origin_path("m_vecZ")?];

		let target_class = target_named
			.class_id(INFERNO_CLASS_NAME)
			.context("target schema lacks CInferno")?;
		let target_fire_pos_root = req_root(target_named, target_class, "m_firePositions")?;
		let target_parent_pos_root = req_root(target_named, target_class, "m_fireParentPositions")?;

		ensure!(
			target_schema.decoder(target_class, &Path::from_slice(&[target_fire_pos_root, 0]))?
				== Decoder::VectorNoscale
				&& target_schema.decoder(target_class, &Path::from_slice(&[target_parent_pos_root, 0]))?
					== Decoder::VectorNoscale,
			"target CInferno fire positions do not use VectorNoscale"
		);

		Ok(Self {
			inner: Some(ActiveInferno {
				schema: InfernoSchema {
					source_schema,
					source_class,
					cell_paths,
					offset_paths,
					fire_delta_roots,
					parent_delta_roots,
					fire_count_path,
					target_fire_pos_root,
					target_parent_pos_root,
				},
				baseline: InfernoState::default(),
				active: HashMap::new(),
			}),
		})
	}

	pub(super) fn apply_to_baseline(
		&self,
		source_class: u32,
		source_fields: &[FieldValue],
		target_fields: &mut Vec<FieldValue>,
	) -> Result<()> {
		let Some(inner) = &self.inner else {
			return Ok(());
		};
		if source_class != inner.schema.source_class {
			return Ok(());
		}
		let mut state = InfernoState::default();
		let diff = inner.schema.apply_fields(&mut state, source_fields)?;
		let active_mask = mask_range(0, state.fire_count.max(1));
		let emitted = inner.schema.encode_positions(
			&state,
			active_mask | diff.fire_touched,
			active_mask | diff.parent_touched,
		);
		FieldEditor::new(target_fields).upsert_all(emitted);
		Ok(())
	}

	pub(super) fn record_baseline(&mut self, source_class: u32, data: &[u8]) -> Result<()> {
		let Some(inner) = &mut self.inner else {
			return Ok(());
		};
		if source_class != inner.schema.source_class {
			return Ok(());
		}
		let (fields, _) = codec::decode_fields(inner.schema.source_schema, source_class, data)?;
		let mut state = InfernoState::default();
		inner.schema.apply_fields(&mut state, &fields)?;
		inner.baseline = state;
		Ok(())
	}

	pub(super) fn observe_packet(
		&mut self,
		entries: &[Entry],
		classes: &EntityClasses,
		is_full_packet: bool,
	) -> Result<Vec<(i32, Vec<FieldValue>)>> {
		let Some(inner) = &mut self.inner else {
			return Ok(Vec::new());
		};
		let mut updates = Vec::new();

		for entry in entries {
			match &entry.command {
				Command::Create { class_id, fields, .. } if *class_id == inner.schema.source_class => {
					let mut state = inner.baseline.clone();
					let diff = inner.schema.apply_fields(&mut state, fields)?;
					let active_mask = mask_range(0, state.fire_count.max(1));
					let emitted = inner.schema.encode_positions(
						&state,
						active_mask | diff.fire_touched,
						active_mask | diff.parent_touched,
					);
					if !emitted.is_empty() {
						updates.push((entry.index, emitted));
					}
					if !is_full_packet {
						inner.active.insert(entry.index, state);
					}
				}
				Command::Update { fields, .. } if classes.get(entry.index) == Some(inner.schema.source_class) => {
					let mut checkpoint_state;
					let state = if is_full_packet {
						checkpoint_state = inner
							.active
							.get(&entry.index)
							.cloned()
							.unwrap_or_else(|| inner.baseline.clone());
						&mut checkpoint_state
					} else {
						inner
							.active
							.entry(entry.index)
							.or_insert_with(|| inner.baseline.clone())
					};
					let old_count = state.fire_count;
					let diff = inner.schema.apply_fields(state, fields)?;
					let (fire_mask, parent_mask) = update_masks(state, old_count, &diff);
					let emitted = inner.schema.encode_positions(state, fire_mask, parent_mask);
					if !emitted.is_empty() {
						updates.push((entry.index, emitted));
					}
				}
				Command::Delete if !is_full_packet => {
					inner.active.remove(&entry.index);
				}
				_ => {}
			}
		}

		Ok(updates)
	}

	pub(super) fn inject_updates(&self, converted: &mut [Entry], updates: Vec<(i32, Vec<FieldValue>)>) {
		for (entity_index, new_fields) in updates {
			if let Ok(idx) = converted.binary_search_by_key(&entity_index, |e| e.index)
				&& let Command::Create { fields, .. } | Command::Update { fields, .. } = &mut converted[idx].command
			{
				FieldEditor::new(fields).upsert_all(new_fields);
			}
		}
	}
}

impl InfernoSchema<'_> {
	fn apply_fields(&self, state: &mut InfernoState, fields: &[FieldValue]) -> Result<FieldDiff> {
		let mut diff = FieldDiff {
			origin_changed: false,
			fire_touched: 0,
			parent_touched: 0,
		};

		for field in fields {
			let p = field.path;
			match (
				self.cell_paths.iter().position(|c| *c == p),
				self.offset_paths.iter().position(|o| *o == p),
				p == self.fire_count_path,
				p.as_slice(),
			) {
				(Some(axis), _, _, _) => {
					state.cell[axis] =
						field_ops::decode_u32(self.source_schema, self.source_class, &p, &field.value)? as f32;
					diff.origin_changed = true;
				}
				(_, Some(axis), _, _) => {
					state.offset[axis] =
						field_ops::decode_f32(self.source_schema, self.source_class, &p, &field.value)?;
					diff.origin_changed = true;
				}
				(_, _, true, _) => {
					let count = decode_i32(self.source_schema, self.source_class, &p, &field.value)?;
					state.fire_count = count.clamp(0, MAX_FIRES as i32) as usize;
				}
				(_, _, _, &[root, elem]) if (0..MAX_FIRES as i32).contains(&elem) => {
					let idx = elem as usize;
					match (
						self.fire_delta_roots.iter().position(|&r| r == root),
						self.parent_delta_roots.iter().position(|&r| r == root),
					) {
						(Some(axis), _) => {
							state.fire_delta[idx][axis] =
								decode_i32(self.source_schema, self.source_class, &p, &field.value)?;
							diff.fire_touched |= 1u64 << idx;
						}
						(_, Some(axis)) => {
							state.parent_delta[idx][axis] =
								decode_i32(self.source_schema, self.source_class, &p, &field.value)?;
							diff.parent_touched |= 1u64 << idx;
						}
						(None, None) => {}
					}
				}
				_ => {}
			}
		}

		Ok(diff)
	}

	fn encode_positions(&self, state: &InfernoState, fire_mask: u64, parent_mask: u64) -> Vec<FieldValue> {
		let mut out = Vec::with_capacity((fire_mask.count_ones() + parent_mask.count_ones()) as usize);
		emit_masked(&mut out, self.target_fire_pos_root, fire_mask, |i| {
			state.fire_position(i)
		});
		emit_masked(&mut out, self.target_parent_pos_root, parent_mask, |i| {
			state.parent_position(i)
		});
		out
	}
}

fn update_masks(state: &InfernoState, old_count: usize, diff: &FieldDiff) -> (u64, u64) {
	let mut fire_mask = diff.fire_touched;
	let mut parent_mask = diff.parent_touched;
	if diff.origin_changed {
		let active = mask_range(0, state.fire_count.max(1));
		fire_mask |= active;
		parent_mask |= active;
	} else if state.fire_count > old_count {
		let grown = mask_range(old_count, state.fire_count);
		fire_mask |= grown;
		parent_mask |= grown;
	}
	(fire_mask, parent_mask)
}

fn emit_masked(out: &mut Vec<FieldValue>, root: i32, mut mask: u64, pos_fn: impl Fn(usize) -> [f32; 3]) {
	while mask != 0 {
		let idx = mask.trailing_zeros() as usize;
		mask &= mask - 1;
		out.push(FieldValue {
			path: Path::from_slice(&[root, idx as i32]),
			value: encode_vector_noscale(pos_fn(idx)),
		});
	}
}

fn encode_vector_noscale(v: [f32; 3]) -> Bits {
	let mut bytes = [0u8; 12];
	bytes[0..4].copy_from_slice(&v[0].to_le_bytes());
	bytes[4..8].copy_from_slice(&v[1].to_le_bytes());
	bytes[8..12].copy_from_slice(&v[2].to_le_bytes());
	Bits::from_bytes(&bytes, 96)
}

fn mask_range(start: usize, end: usize) -> u64 {
	let start = start.min(MAX_FIRES);
	let end = end.min(MAX_FIRES);
	if end <= start {
		return 0;
	}
	let count = end - start;
	let bits = if count >= 64 { u64::MAX } else { (1u64 << count) - 1 };
	bits << start
}

fn find_root(named: &NamedSchema, class_id: u32, key: &str) -> Option<i32> {
	let path = named.find_path(class_id, &[key])?;
	let &[root] = path.as_slice() else {
		return None;
	};
	Some(root)
}

fn decode_i32(schema: &Schema, class_id: u32, path: &Path, bits: &Bits) -> Result<i32> {
	match field_ops::decode_value(schema, class_id, path, bits)? {
		Value::I32(v) => Ok(v),
		Value::U32(v) => Ok(v as i32),
		other => bail!("expected i32, got {other:?}"),
	}
}
