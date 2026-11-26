use crate::codec::{Bits, Command, EntityClasses, Entry, FieldValue, Path, Schema};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::schema_map::{NamedSchema, PAWN_CLASS_NAME};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};

const C4_CLASS_NAME: &str = "CC4";

// 14155 moved duck/bomb-plant camera offsets from client-computed to server-networked fields
// (camera height = 64 + duck_view + duck_root + plant_view). Constants measured from native 14155 demos:
// duck/root slew at 90 u/s (64 Hz); crouching drops view by 18 u; mid-air crouch shifts hull by 9 u
// (compensated by duck_root); planting C4 drops view by 8 u at 0.8 u/tick.
const DUCK_RATE: f32 = 90.0 / 64.0;
const PLANT_RATE: f32 = 0.8;
const DUCK_VIEW: f32 = -18.0;
const AIR_ROOT: f32 = 9.0;
const PLANT_VIEW: f32 = -8.0;
const FL_ONGROUND: u32 = 1;

struct Paths {
	pawn: u32,
	duck_amount: Path,
	flags: Path,
	life_state: Path,
	active_weapon: Path,
	duck_view: Path,
	duck_root: Path,
	bomb_plant_view: Path,
	anim_graph_enabled: Path,
	c4_arming: Option<(u32, Path)>,
}

#[derive(Clone, Copy, Default)]
struct PawnState {
	duck_amount: f32,
	ducking: bool,
	ground: bool,
	dead: bool,
	active_weapon: Option<i32>,
	duck_view: f32,
	duck_root: f32,
	bomb_plant_view: f32,
	sent: Option<[f32; 4]>,
}

impl PawnState {
	fn decode_fields(&mut self, schema: &Schema, paths: &Paths, fields: &[FieldValue]) -> Result<()> {
		for f in fields {
			if f.path == paths.duck_amount {
				self.duck_amount = field_ops::decode_f32(schema, paths.pawn, &f.path, &f.value)?;
			} else if f.path == paths.flags {
				self.ground = field_ops::decode_u32(schema, paths.pawn, &f.path, &f.value)? & FL_ONGROUND != 0;
			} else if f.path == paths.life_state {
				self.dead = field_ops::decode_u32(schema, paths.pawn, &f.path, &f.value)? != 0;
			} else if f.path == paths.active_weapon {
				self.active_weapon = field_ops::read_entity_handle_index(&f.value);
			}
		}
		Ok(())
	}

	fn reset_dead(&mut self) {
		self.ducking = false;
		self.duck_view = 0.0;
		self.duck_root = 0.0;
		self.bomb_plant_view = 0.0;
	}

	fn current_values(&self) -> [f32; 4] {
		[
			self.duck_view,
			self.duck_root,
			self.bomb_plant_view,
			if self.dead { 0.0 } else { 1.0 },
		]
	}
}

fn step_toward(v: f32, to: f32, rate: f32) -> f32 {
	if v < to { (v + rate).min(to) } else { (v - rate).max(to) }
}

fn encode_field(paths: &Paths, path: Path, value: f32) -> FieldValue {
	FieldValue {
		path,
		value: if path == paths.anim_graph_enabled {
			Bits::bit(value != 0.0)
		} else {
			Bits::f32(value)
		},
	}
}

pub(crate) struct PawnFields {
	paths: Paths,
	pawns: BTreeMap<i32, PawnState>,
	arming_c4: BTreeSet<i32>,
	last_tick: Option<u32>,
}

impl PawnFields {
	pub(super) fn new(named: &NamedSchema) -> Result<Self> {
		let pawn = named
			.class_id(PAWN_CLASS_NAME)
			.context("14155 target schema lacks CCSPlayerPawn")?;
		let req = |parts: &[&str]| {
			named
				.find_path(pawn, parts)
				.with_context(|| format!("14155 target schema lacks {PAWN_CLASS_NAME}.{}", parts.join(".")))
		};
		let paths = Paths {
			pawn,
			duck_amount: req(&["m_pMovementServices", "m_flDuckAmount"])?,
			flags: req(&["m_fFlags"])?,
			life_state: req(&["m_lifeState"])?,
			active_weapon: req(&["m_pWeaponServices", "m_hActiveWeapon"])?,
			duck_view: req(&["m_pMovementServices", "m_flDuckViewOffset"])?,
			duck_root: req(&["m_pMovementServices", "m_flDuckRootOffset"])?,
			bomb_plant_view: req(&["m_pMovementServices", "m_flBombPlantViewOffset"])?,
			anim_graph_enabled: req(&["m_bAnimGraphUpdateEnabled"])?,
			c4_arming: named
				.class_id(C4_CLASS_NAME)
				.and_then(|c| Some((c, named.find_path(c, &["m_bStartedArming"])?))),
		};
		Ok(Self {
			paths,
			pawns: BTreeMap::new(),
			arming_c4: BTreeSet::new(),
			last_tick: None,
		})
	}

	pub(super) fn apply(
		&mut self,
		schema: &Schema,
		entries: &mut Vec<Entry>,
		classes: &EntityClasses,
		has_pvs: bool,
		is_full_packet: bool,
		server_tick: u32,
	) -> Result<()> {
		let paths = &self.paths;
		let output_paths = [
			paths.duck_view,
			paths.duck_root,
			paths.bomb_plant_view,
			paths.anim_graph_enabled,
		];

		if is_full_packet {
			// Checkpoints repeat live or settled values on creates without mutating tracked state.
			for entry in entries.iter_mut() {
				let Command::Create { class_id, fields, .. } = &mut entry.command else {
					continue;
				};
				if *class_id != paths.pawn {
					continue;
				}
				let mut state = self.pawns.get(&entry.index).copied().unwrap_or_default();
				let tracked = self.pawns.contains_key(&entry.index);
				state.decode_fields(schema, paths, fields)?;
				if state.dead {
					state.reset_dead();
				} else if !tracked {
					state.ducking = state.duck_amount >= 1.0;
					state.duck_view = DUCK_VIEW * state.duck_amount;
				}
				let now = state.current_values();
				FieldEditor::new(fields).upsert_all(
					output_paths
						.into_iter()
						.zip(now)
						.map(|(path, v)| encode_field(paths, path, v)),
				);
			}
			return Ok(());
		}

		for entry in entries.iter() {
			let (class_id, fields, is_create) = match &entry.command {
				Command::Create { class_id, fields, .. } => (*class_id, fields, true),
				Command::Update { fields, .. } => match classes.get(entry.index) {
					Some(c) => (c, fields, false),
					None => continue,
				},
				Command::Delete => {
					self.pawns.remove(&entry.index);
					self.arming_c4.remove(&entry.index);
					continue;
				}
				_ => continue,
			};

			if is_create {
				self.pawns.remove(&entry.index);
				self.arming_c4.remove(&entry.index);
			}

			if class_id == paths.pawn {
				let fresh = !self.pawns.contains_key(&entry.index);
				let state = self.pawns.entry(entry.index).or_default();
				let prev_duck_amount = state.duck_amount;
				state.decode_fields(schema, paths, fields)?;
				if state.dead {
					state.reset_dead();
				} else if fresh {
					state.ducking = state.duck_amount >= 1.0;
					state.duck_view = DUCK_VIEW * state.duck_amount;
				} else {
					let ducking = if state.duck_amount > prev_duck_amount || state.duck_amount >= 1.0 {
						true
					} else if state.duck_amount < prev_duck_amount || state.duck_amount <= 0.0 {
						false
					} else {
						state.ducking
					};
					if ducking != state.ducking && !state.ground {
						state.duck_root += if ducking { -AIR_ROOT } else { AIR_ROOT };
					}
					state.ducking = ducking;
				}
			} else if let Some((_, arming_path)) = paths.c4_arming.as_ref().filter(|&&(c, _)| c == class_id) {
				for f in fields.iter().filter(|f| f.path == *arming_path) {
					if field_ops::decode_u32(schema, class_id, &f.path, &f.value)? != 0 {
						self.arming_c4.insert(entry.index);
					} else {
						self.arming_c4.remove(&entry.index);
					}
				}
			}
		}

		let ticks = self.last_tick.map_or(1, |t| server_tick.saturating_sub(t).clamp(1, 64));
		self.last_tick = Some(server_tick);
		for state in self.pawns.values_mut() {
			let planting = state.active_weapon.is_some_and(|w| self.arming_c4.contains(&w));
			for _ in 0..ticks {
				state.duck_view = step_toward(state.duck_view, if state.ducking { DUCK_VIEW } else { 0.0 }, DUCK_RATE);
				state.duck_root = step_toward(state.duck_root, 0.0, DUCK_RATE);
				state.bomb_plant_view = step_toward(
					state.bomb_plant_view,
					if planting { PLANT_VIEW } else { 0.0 },
					PLANT_RATE,
				);
			}
		}

		for (&index, state) in &mut self.pawns {
			let now = state.current_values();
			let at = entries.partition_point(|e| e.index < index);
			let entry = entries.get_mut(at).filter(|e| e.index == index).map(|e| &mut e.command);
			let is_create = matches!(entry, Some(Command::Create { .. }));
			if !is_create && state.sent == Some(now) {
				continue;
			}
			let prev_sent = state.sent.unwrap_or([f32::NAN; 4]);
			let mut set: Vec<FieldValue> = output_paths
				.into_iter()
				.zip(now)
				.zip(prev_sent)
				.filter(|&((_, v), prev)| is_create || v != prev)
				.map(|((path, v), _)| encode_field(paths, path, v))
				.collect();
			match entry {
				Some(Command::Create { fields, .. } | Command::Update { fields, .. }) => {
					FieldEditor::new(fields).upsert_all(set);
				}
				Some(_) => continue,
				None => {
					set.sort_by(|a, b| a.path.as_slice().cmp(b.path.as_slice()));
					entries.insert(
						at,
						Entry {
							index,
							command: Command::Update {
								pvs_high_bit: has_pvs.then_some(false),
								fields: set,
							},
						},
					);
				}
			}
			state.sent = Some(now);
		}

		Ok(())
	}
}
