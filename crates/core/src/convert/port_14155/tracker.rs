use super::FL_ONGROUND;
use super::ag2_eval::Ag2Instance;
use super::ag2_symbols::{Ag2Symbols, ClipKind};
use super::effects::{EffectEmitter, PlayerHurtEvent};
use super::inputs::{CardinalDir, build_ag2_inputs, hit_direction};
use super::port::Report;
use super::recipe::{PawnRecipeSlots, PoseRecipe, PoseTask, RecipePaths};
use super::weapons::{TICK_RATE_HZ, WeaponAction, WeaponBaseline, WeaponPaths, WeaponState, weapon_paths_for};
use crate::assets::ag2::{Ag2Bundle, SymbolId};
use crate::codec::{Bits, Command, EntityClasses, Entry, FieldValue, Path, Schema, Value};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::schema_map::{NamedSchema, PAWN_CLASS_NAME};
use crate::demo::NetMessage;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};

const CELL_SIZE_UNITS: f32 = 512.0;
const MIN_DT_SECS: f32 = 1.0 / TICK_RATE_HZ;
const MAX_DT_SECS: f32 = 0.25;
const FLINCH_TIMER_SECS: f32 = 0.35;
const FLINCH_FIRE_TIMER_SECS: f32 = 0.6;
const TELEPORT_RESET_DIST: f32 = 64.0;
const DEPLOY_MAX_TICKS: u32 = 180;
pub(super) const MOVETYPE_LADDER: u64 = 9;

// 14155 moved duck/bomb-plant camera offsets from client-computed to server-networked fields
// (camera height = 64 + duck_view + duck_root + plant_view). Constants measured from native 14155 demos:
// duck/root slew at 90 u/s (64 Hz); crouching drops view by 18 u; mid-air crouch shifts hull by 9 u
// (compensated by duck_root); planting C4 drops view by 8 u at 0.8 u/tick.
const DUCK_RATE: f32 = 90.0 / 64.0;
const PLANT_RATE: f32 = 0.8;
const DUCK_VIEW: f32 = -18.0;
const AIR_ROOT: f32 = 9.0;
const PLANT_VIEW: f32 = -8.0;

fn step_toward(v: f32, to: f32, rate: f32) -> f32 {
	if v < to { (v + rate).min(to) } else { (v - rate).max(to) }
}

struct PawnPaths {
	pawn_class: u32,
	life_state: Path,
	flags: Path,
	move_type: Path,
	eye_angles: Path,
	rotation: Path,
	vel_x: Path,
	vel_y: Path,
	vel_z: Path,
	cell_x: Path,
	cell_y: Path,
	cell_z: Path,
	pos_x: Path,
	pos_y: Path,
	pos_z: Path,
	duck_amount: Path,
	duck_view: Path,
	duck_root: Path,
	bomb_plant_view: Path,
	anim_graph_enabled: Path,
	is_walking: Path,
	is_defusing: Path,
	is_scoped: Path,
	flash_duration: Path,
	flash_max_alpha: Path,
	active_weapon: Path,
	secondary_skeletons: Path,
	secondary_skeletons_0: Path,
	ser_context_iter: Path,
	recipe: RecipePaths,
}

impl PawnPaths {
	fn resolve(schema: &Schema, named: &NamedSchema) -> Result<Self> {
		let pawn_class = named
			.class_id(PAWN_CLASS_NAME)
			.context("14155 target schema lacks CCSPlayerPawn")?;
		let req = |parts: &[&str]| {
			named
				.find_path(pawn_class, parts)
				.with_context(|| format!("14155 target schema lacks {PAWN_CLASS_NAME}.{}", parts.join(".")))
		};
		let secondary_skeletons = req(&["CBodyComponent", "m_animationController/m_vecSecondarySkeletons"])?;
		let mut sec0 = secondary_skeletons.as_slice().to_vec();
		sec0.push(0);
		let secondary_skeletons_0 = Path::from_slice(&sec0);
		let ser_context_iter = req(&[
			"CBodyComponent",
			"m_animationController/m_nServerSerializationContextIteration",
		])?;

		field_ops::check_fixed(
			schema,
			pawn_class,
			&secondary_skeletons,
			&Bits::varint(1),
			Value::U32(1),
		)?;
		field_ops::check_fixed(
			schema,
			pawn_class,
			&secondary_skeletons_0,
			&Bits::varint(12345),
			Value::U32(12345),
		)?;
		field_ops::check_fixed(schema, pawn_class, &ser_context_iter, &Bits::zigzag(1), Value::I32(1))?;

		Ok(Self {
			pawn_class,
			life_state: req(&["m_lifeState"])?,
			flags: req(&["m_fFlags"])?,
			move_type: req(&["m_MoveType"])?,
			eye_angles: req(&["m_angEyeAngles"])?,
			rotation: req(&["CBodyComponent", "m_skeletonInstance/m_angRotation"])?,
			vel_x: req(&["m_vecVelocity/m_vecX"])?,
			vel_y: req(&["m_vecVelocity/m_vecY"])?,
			vel_z: req(&["m_vecVelocity/m_vecZ"])?,
			cell_x: req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_cellX"])?,
			cell_y: req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_cellY"])?,
			cell_z: req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_cellZ"])?,
			pos_x: req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_vecX"])?,
			pos_y: req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_vecY"])?,
			pos_z: req(&["CBodyComponent", "m_skeletonInstance.m_vecOrigin/m_vecZ"])?,
			duck_amount: req(&["m_pMovementServices", "m_flDuckAmount"])?,
			duck_view: req(&["m_pMovementServices", "m_flDuckViewOffset"])?,
			duck_root: req(&["m_pMovementServices", "m_flDuckRootOffset"])?,
			bomb_plant_view: req(&["m_pMovementServices", "m_flBombPlantViewOffset"])?,
			anim_graph_enabled: req(&["m_bAnimGraphUpdateEnabled"])?,
			is_walking: req(&["m_bIsWalking"])?,
			is_defusing: req(&["m_bIsDefusing"])?,
			is_scoped: req(&["m_bIsScoped"])?,
			flash_duration: req(&["m_flFlashDuration"])?,
			flash_max_alpha: req(&["m_flFlashMaxAlpha"])?,
			active_weapon: req(&["m_pWeaponServices", "m_hActiveWeapon"])?,
			secondary_skeletons,
			secondary_skeletons_0,
			ser_context_iter,
			recipe: RecipePaths::resolve(named, pawn_class)?,
		})
	}
}

#[derive(Clone, Default)]
struct PawnBaseline {
	life_state: u32,
	flags: u32,
	move_type: u64,
	duck_amount: f32,
	is_walking: bool,
	is_defusing: bool,
	is_scoped: bool,
	flash_duration: f32,
	flash_max_alpha: f32,
	active_weapon_handle: Option<u32>,
}

pub(super) struct PawnState {
	life_state: u32,
	pub(super) flags: u32,
	pub(super) move_type: u64,
	pub(super) eye_pitch: f32,
	pub(super) eye_yaw: f32,
	pub(super) rotation_yaw: f32,
	pub(super) prev_rotation_yaw: f32,
	pub(super) rotation_init: bool,
	pub(super) vel: [f32; 3],
	cell: [f32; 3],
	pos: [f32; 3],
	prev_origin: [f32; 3],
	origin_init: bool,
	pub(super) duck_amount: f32,
	pub(super) is_walking: bool,
	pub(super) is_defusing: bool,
	pub(super) is_scoped: bool,
	flash_duration: f32,
	pub(super) flash_max_alpha: f32,
	pub(super) flash_remaining: f32,
	active_weapon_handle: Option<u32>,
	active_weapon_entity: Option<i32>,
	pub(super) deploying: bool,
	pub(super) deploy_just_started: bool,
	deploy_ticks: u32,
	last_ag2_action: SymbolId,
	last_ag2_weapon_type: SymbolId,
	last_ag2_weapon_cat: SymbolId,
	pub(super) prev_move_type_id: Option<SymbolId>,
	pub(super) loco_history: [([f32; 2], f32); 8],
	pub(super) loco_hist_len: usize,
	pub(super) loco_hist_pos: usize,
	pub(super) loco_action: SymbolId,
	pub(super) loco_ticks: u64,
	pub(super) loco_since: u64,
	pub(super) loco_armed: bool,
	pub(super) plant_dir: SymbolId,
	pub(super) plant_from: f32,
	pub(super) last_ground_z: f32,
	pub(super) ground_z_init: bool,
	pub(super) ladder_cycle: f32,
	pub(super) prev_move_dir: SymbolId,
	pub(super) land_timer: f32,
	pub(super) flinch_head_type: SymbolId,
	flinch_head_timer: f32,
	pub(super) flinch_head_restart: bool,
	pub(super) flinch_body_type: SymbolId,
	flinch_body_timer: f32,
	pub(super) flinch_body_restart: bool,
	pub(super) flinch_fire_timer: f32,
	instance: Ag2Instance,
	slots: PawnRecipeSlots,
	sent_sec_handle: Option<u32>,
	ser_context_iter: i32,
	cam_ducking: bool,
	cam_duck_view: f32,
	cam_duck_root: f32,
	cam_plant_view: f32,
	sent_cam: Option<[f32; 4]>,
}

impl PawnState {
	fn new(base: &PawnBaseline, bundle: &Ag2Bundle, syms: &Ag2Symbols) -> Self {
		let raw_handle = base.active_weapon_handle;
		Self {
			life_state: base.life_state,
			flags: base.flags,
			move_type: base.move_type,
			eye_pitch: 0.0,
			eye_yaw: 0.0,
			rotation_yaw: 0.0,
			prev_rotation_yaw: 0.0,
			rotation_init: false,
			vel: [0.0; 3],
			cell: [0.0; 3],
			pos: [0.0; 3],
			prev_origin: [0.0; 3],
			origin_init: false,
			duck_amount: base.duck_amount,
			is_walking: base.is_walking,
			is_defusing: base.is_defusing,
			is_scoped: base.is_scoped,
			flash_duration: base.flash_duration,
			flash_max_alpha: base.flash_max_alpha,
			flash_remaining: 0.0,
			active_weapon_handle: raw_handle,
			active_weapon_entity: raw_handle
				.and_then(|h| field_ops::parse_entity_handle(u64::from(h)))
				.map(|(_, idx)| idx),
			deploying: false,
			deploy_just_started: false,
			deploy_ticks: 0,
			last_ag2_action: syms.action_idle,
			last_ag2_weapon_type: syms.weapon_knife,
			last_ag2_weapon_cat: syms.weapon_category_knife,
			prev_move_type_id: None,
			loco_history: [([0.0, 0.0], 0.0); 8],
			loco_hist_len: 0,
			loco_hist_pos: 0,
			loco_action: syms.empty,
			loco_ticks: 0,
			loco_since: 0,
			loco_armed: false,
			plant_dir: syms.dir_n,
			plant_from: 0.0,
			last_ground_z: 0.0,
			ground_z_init: false,
			ladder_cycle: 0.0,
			prev_move_dir: syms.dir_n,
			land_timer: 0.0,
			flinch_head_type: syms.empty,
			flinch_head_timer: 0.0,
			flinch_head_restart: false,
			flinch_body_type: syms.empty,
			flinch_body_timer: 0.0,
			flinch_body_restart: false,
			flinch_fire_timer: 0.0,
			instance: Ag2Instance::new(bundle),
			slots: PawnRecipeSlots::default(),
			sent_sec_handle: None,
			ser_context_iter: 1,
			cam_ducking: false,
			cam_duck_view: 0.0,
			cam_duck_root: 0.0,
			cam_plant_view: 0.0,
			sent_cam: None,
		}
	}

	fn reset_loco(&mut self, syms: &Ag2Symbols) {
		self.loco_hist_len = 0;
		self.loco_hist_pos = 0;
		self.loco_action = syms.empty;
		self.loco_ticks = 0;
		self.loco_since = 0;
		self.loco_armed = false;
		self.plant_dir = syms.dir_n;
		self.plant_from = 0.0;
	}

	pub(super) fn world_origin(&self) -> [f32; 3] {
		[
			self.cell[0] * CELL_SIZE_UNITS + self.pos[0],
			self.cell[1] * CELL_SIZE_UNITS + self.pos[1],
			self.cell[2] * CELL_SIZE_UNITS + self.pos[2],
		]
	}

	fn reset_cam_dead(&mut self) {
		self.cam_ducking = false;
		self.cam_duck_view = 0.0;
		self.cam_duck_root = 0.0;
		self.cam_plant_view = 0.0;
	}

	fn cam_values(&self) -> [f32; 4] {
		[
			self.cam_duck_view,
			self.cam_duck_root,
			self.cam_plant_view,
			if self.life_state != 0 { 0.0 } else { 1.0 },
		]
	}

	fn decode_fields(&mut self, schema: &Schema, pp: &PawnPaths, fields: &[FieldValue], is_create: bool) -> Result<()> {
		let c = pp.pawn_class;
		let prev_duck_amount = self.duck_amount;
		for f in fields {
			match f.path {
				p if p == pp.life_state => self.life_state = field_ops::decode_u32(schema, c, &p, &f.value)?,
				p if p == pp.flags => self.flags = field_ops::decode_u32(schema, c, &p, &f.value)?,
				p if p == pp.move_type => self.move_type = field_ops::decode_u64(schema, c, &p, &f.value)?,
				p if p == pp.eye_angles => {
					if let Value::Vec3(ang) = field_ops::decode_value(schema, c, &p, &f.value)? {
						self.eye_pitch = ang[0];
						self.eye_yaw = ang[1];
					}
				}
				p if p == pp.rotation => {
					if let Value::Vec3(ang) = field_ops::decode_value(schema, c, &p, &f.value)? {
						self.rotation_yaw = ang[1];
						if !self.rotation_init {
							self.prev_rotation_yaw = ang[1];
							self.rotation_init = true;
						}
					}
				}
				p if p == pp.vel_x => self.vel[0] = field_ops::decode_f32(schema, c, &p, &f.value)?,
				p if p == pp.vel_y => self.vel[1] = field_ops::decode_f32(schema, c, &p, &f.value)?,
				p if p == pp.vel_z => self.vel[2] = field_ops::decode_f32(schema, c, &p, &f.value)?,
				p if p == pp.cell_x => self.cell[0] = field_ops::decode_u32(schema, c, &p, &f.value)? as f32,
				p if p == pp.cell_y => self.cell[1] = field_ops::decode_u32(schema, c, &p, &f.value)? as f32,
				p if p == pp.cell_z => self.cell[2] = field_ops::decode_u32(schema, c, &p, &f.value)? as f32,
				p if p == pp.pos_x => self.pos[0] = field_ops::decode_f32(schema, c, &p, &f.value)?,
				p if p == pp.pos_y => self.pos[1] = field_ops::decode_f32(schema, c, &p, &f.value)?,
				p if p == pp.pos_z => self.pos[2] = field_ops::decode_f32(schema, c, &p, &f.value)?,
				p if p == pp.duck_amount => self.duck_amount = field_ops::decode_f32(schema, c, &p, &f.value)?,
				p if p == pp.is_walking => self.is_walking = field_ops::decode_u32(schema, c, &p, &f.value)? != 0,
				p if p == pp.is_defusing => self.is_defusing = field_ops::decode_u32(schema, c, &p, &f.value)? != 0,
				p if p == pp.is_scoped => self.is_scoped = field_ops::decode_u32(schema, c, &p, &f.value)? != 0,
				p if p == pp.flash_duration => {
					self.flash_duration = field_ops::decode_f32(schema, c, &p, &f.value)?;
					self.flash_remaining = self.flash_duration.max(0.0);
				}
				p if p == pp.flash_max_alpha => {
					self.flash_max_alpha = field_ops::decode_f32(schema, c, &p, &f.value)?;
				}
				p if p == pp.active_weapon => {
					let prev_entity = self.active_weapon_entity;
					match field_ops::read_entity_handle(&f.value) {
						Some((handle, idx)) => {
							self.active_weapon_handle = Some(handle);
							self.active_weapon_entity = Some(idx);
							if !is_create && prev_entity != Some(idx) {
								self.deploying = true;
								self.deploy_just_started = true;
								self.deploy_ticks = 0;
							}
						}
						None => {
							self.active_weapon_handle = None;
							self.active_weapon_entity = None;
							self.deploying = false;
							self.deploy_just_started = false;
						}
					}
				}
				_ => {}
			}
		}
		if self.life_state != 0 {
			self.reset_cam_dead();
		} else if is_create {
			self.cam_ducking = self.duck_amount >= 1.0;
			self.cam_duck_view = DUCK_VIEW * self.duck_amount;
		} else {
			let ducking = if self.duck_amount > prev_duck_amount || self.duck_amount >= 1.0 {
				true
			} else if self.duck_amount < prev_duck_amount || self.duck_amount <= 0.0 {
				false
			} else {
				self.cam_ducking
			};
			if ducking != self.cam_ducking && (self.flags & FL_ONGROUND) == 0 {
				self.cam_duck_root += if ducking { -AIR_ROOT } else { AIR_ROOT };
			}
			self.cam_ducking = ducking;
		}
		Ok(())
	}

	fn clear_dead_state(&mut self, syms: &Ag2Symbols) {
		self.flinch_head_type = syms.empty;
		self.flinch_head_timer = 0.0;
		self.flinch_head_restart = false;
		self.flinch_body_type = syms.empty;
		self.flinch_body_timer = 0.0;
		self.flinch_body_restart = false;
		self.flinch_fire_timer = 0.0;
		self.flash_remaining = 0.0;
		self.land_timer = 0.0;
		self.deploying = false;
		self.deploy_just_started = false;
		self.deploy_ticks = 0;
		self.last_ag2_action = syms.action_idle;
		self.origin_init = false;
		self.reset_loco(syms);
		self.instance.reset();
	}
}

fn clip_kind_finished(recipe: Option<&PoseRecipe>, syms: &Ag2Symbols, kind: ClipKind) -> bool {
	let Some(recipe) = recipe else {
		return true;
	};
	for task in &recipe.tasks {
		if let PoseTask::Sample {
			resource_idx,
			time_norm,
		} = *task
			&& syms.clip_kind(resource_idx) == kind
			&& time_norm < 0.999
		{
			return false;
		}
	}
	true
}

pub(super) struct Ag2Tracker {
	pawn_paths: PawnPaths,
	weapon_paths: BTreeMap<u32, Option<WeaponPaths>>,
	pawn_baseline: PawnBaseline,
	weapon_baselines: BTreeMap<u32, WeaponBaseline>,
	pawns: BTreeMap<i32, PawnState>,
	weapons: BTreeMap<i32, WeaponState>,
	active_weapons: Vec<i32>,
	prev_tick: u32,
	cam_last_tick: Option<u32>,
}

pub(super) struct ApplyCtx<'a> {
	pub(super) schema: &'a Schema,
	pub(super) named: &'a NamedSchema,
	pub(super) bundle: &'a Ag2Bundle,
	pub(super) syms: &'a Ag2Symbols,
	pub(super) classes: &'a EntityClasses,
	pub(super) out_of_pvs: &'a [i32],
	pub(super) hurt_events: &'a [PlayerHurtEvent],
	pub(super) has_pvs: bool,
	pub(super) is_full_packet: bool,
	pub(super) server_tick: u32,
	pub(super) effects: &'a mut EffectEmitter,
	pub(super) extra_msgs: &'a mut Vec<NetMessage>,
	pub(super) report: &'a mut Report,
}

impl Ag2Tracker {
	pub(super) fn new(schema: &Schema, named: &NamedSchema) -> Result<Self> {
		Ok(Self {
			pawn_paths: PawnPaths::resolve(schema, named)?,
			weapon_paths: BTreeMap::new(),
			pawn_baseline: PawnBaseline::default(),
			weapon_baselines: BTreeMap::new(),
			pawns: BTreeMap::new(),
			weapons: BTreeMap::new(),
			active_weapons: Vec::new(),
			prev_tick: 0,
			cam_last_tick: None,
		})
	}

	pub(super) fn wants_baseline(&mut self, schema: &Schema, named: &NamedSchema, class_id: u32) -> Result<bool> {
		Ok(class_id == self.pawn_paths.pawn_class
			|| weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)?.is_some())
	}

	pub(super) fn weapon_h_sequence_path(
		&mut self,
		schema: &Schema,
		named: &NamedSchema,
		class_id: u32,
	) -> Result<Option<Path>> {
		Ok(weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)?.map(|wp| wp.h_sequence))
	}

	pub(super) fn record_baseline(
		&mut self,
		schema: &Schema,
		named: &NamedSchema,
		class_id: u32,
		fields: &[FieldValue],
	) -> Result<()> {
		if class_id == self.pawn_paths.pawn_class {
			let pp = &self.pawn_paths;
			let mut base = PawnBaseline::default();
			for f in fields {
				match f.path {
					p if p == pp.life_state => base.life_state = field_ops::decode_u32(schema, class_id, &p, &f.value)?,
					p if p == pp.flags => base.flags = field_ops::decode_u32(schema, class_id, &p, &f.value)?,
					p if p == pp.move_type => base.move_type = field_ops::decode_u64(schema, class_id, &p, &f.value)?,
					p if p == pp.duck_amount => {
						base.duck_amount = field_ops::decode_f32(schema, class_id, &p, &f.value)?
					}
					p if p == pp.is_walking => {
						base.is_walking = field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0;
					}
					p if p == pp.is_defusing => {
						base.is_defusing = field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0;
					}
					p if p == pp.is_scoped => {
						base.is_scoped = field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0;
					}
					p if p == pp.flash_duration => {
						base.flash_duration = field_ops::decode_f32(schema, class_id, &p, &f.value)?;
					}
					p if p == pp.flash_max_alpha => {
						base.flash_max_alpha = field_ops::decode_f32(schema, class_id, &p, &f.value)?;
					}
					p if p == pp.active_weapon => {
						base.active_weapon_handle = field_ops::read_entity_handle(&f.value).map(|(h, _)| h);
					}
					_ => {}
				}
			}
			self.pawn_baseline = base;
			return Ok(());
		}

		let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)? else {
			return Ok(());
		};
		let mut base = WeaponBaseline::default();
		for f in fields {
			match f.path {
				p if wp.item_def == Some(p) => {
					base.item_def = Some(field_ops::decode_u32(schema, class_id, &p, &f.value)?);
				}
				p if wp.silencer_on == Some(p) => {
					base.silencer_on = Some(field_ops::decode_u32(schema, class_id, &p, &f.value)? != 0);
				}
				p if p == wp.clip1 => {
					base.clip1 = Some(field_ops::decode_u32(schema, class_id, &p, &f.value)? as i32);
				}
				p if wp.reserve_ammo_0 == Some(p) => {
					base.reserve_ammo = Some(field_ops::read_zigzag32(&f.value)?);
				}
				_ => {}
			}
		}
		self.weapon_baselines.insert(class_id, base);
		Ok(())
	}

	pub(super) fn apply(&mut self, ctx: &mut ApplyCtx<'_>, entries: &mut Vec<Entry>) -> Result<()> {
		if ctx.is_full_packet {
			return self.apply_full_packet(ctx.schema, ctx.named, entries);
		}

		let schema = ctx.schema;
		let named = ctx.named;
		let bundle = ctx.bundle;
		let syms = ctx.syms;
		let server_tick = ctx.server_tick;
		let has_pvs = ctx.has_pvs;

		let dt = if self.prev_tick == 0 {
			MIN_DT_SECS
		} else {
			(server_tick.saturating_sub(self.prev_tick) as f32 / TICK_RATE_HZ).clamp(MIN_DT_SECS, MAX_DT_SECS)
		};
		self.prev_tick = server_tick;

		for w in self.weapons.values_mut() {
			w.advance_timers(dt, syms);
		}
		for p in self.pawns.values_mut() {
			p.flinch_head_restart = false;
			p.flinch_body_restart = false;
			if p.flinch_head_timer > 0.0 {
				p.flinch_head_timer -= dt;
				if p.flinch_head_timer <= 0.0 {
					p.flinch_head_type = syms.empty;
				}
			}
			if p.flinch_body_timer > 0.0 {
				p.flinch_body_timer -= dt;
				if p.flinch_body_timer <= 0.0 {
					p.flinch_body_type = syms.empty;
				}
			}
			if p.flinch_fire_timer > 0.0 {
				p.flinch_fire_timer = (p.flinch_fire_timer - dt).max(0.0);
			}
			if p.flash_remaining > 0.0 {
				p.flash_remaining = (p.flash_remaining - dt).max(0.0);
			}
			if p.land_timer > 0.0 {
				p.land_timer = (p.land_timer - dt).max(0.0);
			}
		}

		let mut created_pawns = BTreeSet::new();
		let mut created_weapons = BTreeSet::new();
		let mut skipped_pawns = BTreeSet::new();
		let mut skipped_weapons = BTreeSet::new();

		for entry in entries.iter_mut() {
			let idx = entry.index;
			match &mut entry.command {
				Command::Create { class_id, fields, .. } => {
					self.pawns.remove(&idx);
					self.weapons.remove(&idx);
					if *class_id == self.pawn_paths.pawn_class {
						let mut pawn = PawnState::new(&self.pawn_baseline, bundle, syms);
						pawn.decode_fields(schema, &self.pawn_paths, fields, true)?;
						self.pawns.insert(idx, pawn);
						created_pawns.insert(idx);
					} else if let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, *class_id)? {
						fields.retain(|f| f.path != wp.h_sequence);
						let base = self.weapon_baselines.get(class_id).cloned().unwrap_or_default();
						let mut wpn = WeaponState::new(*class_id, &wp.class_name, &base, syms);
						wpn.decode_fields(schema, wp, fields, true, syms)?;
						self.weapons.insert(idx, wpn);
						created_weapons.insert(idx);
					}
				}
				Command::Update { fields, .. } => {
					let Some(class_id) = ctx.classes.get(idx) else { continue };
					if class_id == self.pawn_paths.pawn_class {
						if let Some(pawn) = self.pawns.get_mut(&idx) {
							pawn.decode_fields(schema, &self.pawn_paths, fields, false)?;
						}
					} else if let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, class_id)? {
						fields.retain(|f| {
							f.path != wp.h_sequence && f.path != wp.seq_start_time && Some(f.path) != wp.anim_time
						});
						if let Some(wpn) = self.weapons.get_mut(&idx) {
							wpn.decode_fields(schema, wp, fields, false, syms)?;
						}
					}
				}
				Command::Leave => {
					if self.pawns.contains_key(&idx) {
						skipped_pawns.insert(idx);
					}
					if self.weapons.contains_key(&idx) {
						skipped_weapons.insert(idx);
					}
				}
				Command::Delete => {
					self.pawns.remove(&idx);
					self.weapons.remove(&idx);
					skipped_pawns.insert(idx);
					skipped_weapons.insert(idx);
				}
				Command::UpdateNoFields { .. } => {}
			}
		}

		for hurt in ctx.hurt_events {
			let attacker_origin = hurt
				.attacker_entity
				.and_then(|aid| self.pawns.get(&aid))
				.map(PawnState::world_origin);
			let Some(victim) = self.pawns.get_mut(&hurt.victim_entity) else {
				continue;
			};
			if victim.life_state != 0 {
				continue;
			}
			let facing = if victim.rotation_init {
				victim.rotation_yaw
			} else {
				victim.eye_yaw
			};
			let dir = hit_direction(victim.world_origin(), facing, attacker_origin);
			if hurt.hitgroup == 1 {
				victim.flinch_head_type = match dir {
					CardinalDir::North => syms.flinch_head_north,
					CardinalDir::South => syms.flinch_head_south,
					CardinalDir::East => syms.flinch_head_east,
					CardinalDir::West => syms.flinch_head_west,
				};
				victim.flinch_head_timer = FLINCH_TIMER_SECS;
				victim.flinch_head_restart = true;
			} else {
				victim.flinch_body_type = match hurt.hitgroup {
					3 => match dir {
						CardinalDir::South => syms.flinch_body_stomach_south,
						_ => syms.flinch_body_stomach_north,
					},
					4 => syms.flinch_body_arm_left,
					5 => syms.flinch_body_arm_right,
					6 => syms.flinch_body_leg_left,
					7 => syms.flinch_body_leg_right,
					_ => match dir {
						CardinalDir::North => syms.flinch_body_chest_north,
						CardinalDir::South => syms.flinch_body_chest_south,
						CardinalDir::East => syms.flinch_body_chest_east,
						CardinalDir::West => syms.flinch_body_chest_west,
					},
				};
				victim.flinch_body_timer = FLINCH_TIMER_SECS;
				victim.flinch_body_restart = true;
			}
			if matches!(hurt.weapon.as_str(), "inferno" | "molotov" | "incgrenade") {
				victim.flinch_fire_timer = FLINCH_FIRE_TIMER_SECS;
			}
			ctx.report.flinches_triggered += 1;
		}

		self.active_weapons.clear();
		for pawn in self.pawns.values() {
			if pawn.life_state == 0
				&& let Some(w_idx) = pawn.active_weapon_entity
			{
				self.active_weapons.push(w_idx);
			}
		}
		for (&w_idx, wpn) in &mut self.weapons {
			let now_active = self.active_weapons.contains(&w_idx);
			let was_active = wpn.is_active;
			wpn.is_active = now_active;
			if now_active && !was_active {
				wpn.deploy_tick = Some(server_tick.saturating_add(1).saturating_mul(2));
			} else if !now_active && was_active {
				wpn.action = WeaponAction::idle(syms);
			}
		}

		// Defer `sent_*` mutations while out-of-PVS so re-entering visibility emits the pending delta.
		for (&w_idx, wpn) in &mut self.weapons {
			let is_create = created_weapons.contains(&w_idx);
			if skipped_weapons.contains(&w_idx) || (!is_create && ctx.out_of_pvs.binary_search(&w_idx).is_ok()) {
				continue;
			}
			let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, wpn.class_id)? else {
				continue;
			};

			let active = wpn.is_active;
			let deploy_tick = if active { wpn.deploy_tick } else { None };
			let alg = if active { 6 } else { 2 };
			let master = i32::from(active);
			let mut wpn_out = Vec::new();
			if is_create || wpn.sent_alg != Some(alg) {
				wpn_out.push(FieldValue {
					path: wp.anim_alg,
					value: Bits::varint(u64::from(alg)),
				});
				wpn.sent_alg = Some(alg);
			}
			if is_create || wpn.sent_master != Some(master) {
				wpn_out.push(FieldValue {
					path: wp.sec_master_count,
					value: Bits::zigzag(master),
				});
				wpn.sent_master = Some(master);
			}
			if let Some(dtick) = deploy_tick
				&& (is_create || wpn.sent_deploy_tick != Some(dtick))
			{
				wpn_out.push(FieldValue {
					path: wp.deploy_tick,
					value: Bits::varint(u64::from(dtick)),
				});
				wpn.sent_deploy_tick = Some(dtick);
			}
			if !wpn_out.is_empty() {
				field_ops::merge_entity_fields(entries, w_idx, has_pvs, wpn_out);
			}
		}

		let cam_ticks = self
			.cam_last_tick
			.map_or(1, |t| server_tick.saturating_sub(t).clamp(1, 64));
		self.cam_last_tick = Some(server_tick);
		for pawn in self.pawns.values_mut() {
			let planting = pawn
				.active_weapon_entity
				.and_then(|w| self.weapons.get(&w))
				.is_some_and(|w| w.started_arming);
			for _ in 0..cam_ticks {
				pawn.cam_duck_view = step_toward(
					pawn.cam_duck_view,
					if pawn.cam_ducking { DUCK_VIEW } else { 0.0 },
					DUCK_RATE,
				);
				pawn.cam_duck_root = step_toward(pawn.cam_duck_root, 0.0, DUCK_RATE);
				pawn.cam_plant_view =
					step_toward(pawn.cam_plant_view, if planting { PLANT_VIEW } else { 0.0 }, PLANT_RATE);
			}
		}

		let cam_paths = [
			self.pawn_paths.duck_view,
			self.pawn_paths.duck_root,
			self.pawn_paths.bomb_plant_view,
			self.pawn_paths.anim_graph_enabled,
		];
		for (&pawn_idx, pawn) in &mut self.pawns {
			let is_create = created_pawns.contains(&pawn_idx);
			if skipped_pawns.contains(&pawn_idx) || (!is_create && ctx.out_of_pvs.binary_search(&pawn_idx).is_ok()) {
				continue;
			}

			let mut pawn_out = Vec::new();
			let alive = pawn.life_state == 0;
			let raw_handle = if alive { pawn.active_weapon_handle } else { None };
			let active_wpn_idx = if alive { pawn.active_weapon_entity } else { None };

			if is_create {
				pawn.ser_context_iter = 1;
				pawn.sent_sec_handle = raw_handle;
				pawn_out.push(FieldValue {
					path: self.pawn_paths.secondary_skeletons,
					value: Bits::varint(u64::from(raw_handle.is_some())),
				});
				if let Some(h) = raw_handle {
					pawn_out.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons_0,
						value: Bits::varint(u64::from(h)),
					});
				}
				pawn_out.push(FieldValue {
					path: self.pawn_paths.ser_context_iter,
					value: Bits::zigzag(pawn.ser_context_iter),
				});
			} else if raw_handle != pawn.sent_sec_handle {
				let prev_len = usize::from(pawn.sent_sec_handle.is_some());
				let new_len = usize::from(raw_handle.is_some());
				if new_len != prev_len {
					pawn_out.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons,
						value: Bits::varint(new_len as u64),
					});
				}
				if let Some(h) = raw_handle {
					pawn_out.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons_0,
						value: Bits::varint(u64::from(h)),
					});
				}
				pawn.sent_sec_handle = raw_handle;
				pawn.ser_context_iter += 1;
				pawn_out.push(FieldValue {
					path: self.pawn_paths.ser_context_iter,
					value: Bits::zigzag(pawn.ser_context_iter),
				});
			}

			let cam_now = pawn.cam_values();
			if is_create || pawn.sent_cam != Some(cam_now) {
				let prev_cam = pawn.sent_cam.unwrap_or([f32::NAN; 4]);
				for ((path, val), prev) in cam_paths.into_iter().zip(cam_now).zip(prev_cam) {
					if is_create || val != prev {
						pawn_out.push(FieldValue {
							path,
							value: if path == self.pawn_paths.anim_graph_enabled {
								Bits::bit(val != 0.0)
							} else {
								Bits::f32(val)
							},
						});
					}
				}
				pawn.sent_cam = Some(cam_now);
			}

			if !alive {
				pawn.clear_dead_state(syms);
				pawn.slots.emit_dead(&self.pawn_paths.recipe, is_create, &mut pawn_out);
				if !pawn_out.is_empty() {
					field_ops::merge_entity_fields(entries, pawn_idx, has_pvs, pawn_out);
				}
				continue;
			}

			let cur_origin = pawn.world_origin();
			if pawn.origin_init {
				let dx = cur_origin[0] - pawn.prev_origin[0] - pawn.vel[0] * dt;
				let dy = cur_origin[1] - pawn.prev_origin[1] - pawn.vel[1] * dt;
				let dz = cur_origin[2] - pawn.prev_origin[2] - pawn.vel[2] * dt;
				if libm::sqrtf(dx * dx + dy * dy + dz * dz) > TELEPORT_RESET_DIST {
					pawn.instance.reset();
					pawn.reset_loco(syms);
					pawn.deploying = false;
					pawn.deploy_just_started = false;
				}
			}
			pawn.prev_origin = cur_origin;
			pawn.origin_init = true;

			if let Some(wi) = active_wpn_idx
				&& let Some(w) = self.weapons.get_mut(&wi)
				&& w.deploy_state_this_tick
			{
				w.deploy_state_this_tick = false;
				if !pawn.deploying && w.action.action == syms.action_idle {
					pawn.deploying = true;
					pawn.deploy_ticks = 0;
					pawn.deploy_just_started = true;
				}
			}

			let active_wpn = active_wpn_idx.and_then(|wi| self.weapons.get(&wi));
			let (mut inputs, action_sym, action_started, weapon_type_sym, weapon_cat_sym, in_place_fire) =
				build_ag2_inputs(pawn, active_wpn, syms, dt);

			// Re-entering the same action (quick-switch deploy or repeated shot) requires a zero-time idle tick.
			if action_started && action_sym != syms.action_idle && pawn.last_ag2_action == action_sym && !in_place_fire
			{
				let prev_wt = pawn.last_ag2_weapon_type;
				let prev_wc = pawn.last_ag2_weapon_cat;
				if prev_wt != weapon_type_sym {
					inputs.set_id(syms.ctrl.weapon_type, prev_wt);
					inputs.set_id(syms.ctrl.weapon_category, prev_wc);
				}
				inputs.set_id(syms.ctrl.action, syms.action_idle);
				let _ = pawn.instance.step(bundle, syms, &inputs, 0.0)?;
				inputs.set_id(syms.ctrl.weapon_type, weapon_type_sym);
				inputs.set_id(syms.ctrl.weapon_category, weapon_cat_sym);
				inputs.set_id(syms.ctrl.action, action_sym);
			}
			pawn.last_ag2_action = action_sym;
			pawn.last_ag2_weapon_type = weapon_type_sym;
			pawn.last_ag2_weapon_cat = weapon_cat_sym;

			let output = pawn.instance.step(bundle, syms, &inputs, dt)?;
			if pawn.deploying {
				let just_started = pawn.deploy_just_started;
				pawn.deploy_ticks = pawn.deploy_ticks.saturating_add(1);
				pawn.deploy_just_started = false;
				if (!just_started && clip_kind_finished(output.recipe.as_ref(), syms, ClipKind::Draw))
					|| pawn.deploy_ticks >= DEPLOY_MAX_TICKS
				{
					pawn.deploying = false;
				}
			}
			if let Some(wi) = active_wpn_idx
				&& let Some(w) = self.weapons.get_mut(&wi)
				&& !w.action.reset_this_tick
			{
				let done_kind = if w.action.action == syms.action_reload && !w.in_reload {
					Some(ClipKind::Reload)
				} else if w.action.action == syms.action_attack
					&& (w.action.attack_type == syms.attack_gun_primaryfire
						|| w.action.attack_type == syms.attack_gun_secondaryfire)
				{
					Some(ClipKind::Shoot)
				} else {
					None
				};
				if let Some(kind) = done_kind
					&& clip_kind_finished(output.recipe.as_ref(), syms, kind)
				{
					w.action = WeaponAction::idle(syms);
				}
			}
			if let Some(ref recipe) = output.recipe {
				pawn.slots
					.emit_delta(&self.pawn_paths.recipe, recipe, server_tick, is_create, &mut pawn_out)?;
				ctx.report.recipes_emitted += 1;
			}

			if !pawn_out.is_empty() {
				field_ops::merge_entity_fields(entries, pawn_idx, has_pvs, pawn_out);
			}

			if let Some(weapon_handle) = raw_handle {
				for ev in &output.particles {
					if ctx.effects.emit_particle(ev, bundle, weapon_handle, ctx.extra_msgs)? {
						ctx.report.particles_emitted += 1;
					}
				}
			}

			if let Some(wi) = active_wpn_idx
				&& let Some(w) = self.weapons.get_mut(&wi)
				&& let Some((rem, bone_token)) = w.action.pending_mag_drop
				&& rem <= 1e-5
			{
				w.action.pending_mag_drop = None;
				w.action.mag_dropped_this_reload = true;
				ctx.effects.emit_mag_drop(pawn_idx, bone_token, ctx.extra_msgs);
				ctx.report.mag_drops_emitted += 1;
			}
		}

		Ok(())
	}

	fn apply_full_packet(&mut self, schema: &Schema, named: &NamedSchema, entries: &mut [Entry]) -> Result<()> {
		for entry in entries.iter_mut() {
			let Command::Create { class_id, fields, .. } = &mut entry.command else {
				continue;
			};
			if *class_id == self.pawn_paths.pawn_class {
				let (life_state, active_weapon_handle, ser_context_iter) =
					if let Some(pawn) = self.pawns.get(&entry.index) {
						(pawn.life_state, pawn.active_weapon_handle, pawn.ser_context_iter.max(1))
					} else {
						let mut life = self.pawn_baseline.life_state;
						let mut handle = self.pawn_baseline.active_weapon_handle;
						for f in fields.iter() {
							if f.path == self.pawn_paths.life_state {
								life = field_ops::decode_u32(schema, self.pawn_paths.pawn_class, &f.path, &f.value)?;
							} else if f.path == self.pawn_paths.active_weapon {
								handle = field_ops::read_entity_handle(&f.value).map(|(h, _)| h);
							}
						}
						(life, handle, 1)
					};
				let mut extra = Vec::new();
				let (mut cam_duck_view, mut cam_duck_root, mut cam_plant_view, mut cam_dead) =
					if let Some(pawn) = self.pawns.get(&entry.index) {
						(
							pawn.cam_duck_view,
							pawn.cam_duck_root,
							pawn.cam_plant_view,
							pawn.life_state != 0,
						)
					} else {
						(0.0, 0.0, 0.0, false)
					};
				let tracked = self.pawns.contains_key(&entry.index);
				let mut fp_duck = 0.0f32;
				for f in fields.iter() {
					if f.path == self.pawn_paths.duck_amount {
						fp_duck = field_ops::decode_f32(schema, self.pawn_paths.pawn_class, &f.path, &f.value)?;
					} else if f.path == self.pawn_paths.life_state {
						cam_dead = field_ops::decode_u32(schema, self.pawn_paths.pawn_class, &f.path, &f.value)? != 0;
					}
				}
				if cam_dead {
					cam_duck_view = 0.0;
					cam_duck_root = 0.0;
					cam_plant_view = 0.0;
				} else if !tracked {
					cam_duck_view = DUCK_VIEW * fp_duck;
				}
				for (path, val) in [
					(self.pawn_paths.duck_view, cam_duck_view),
					(self.pawn_paths.duck_root, cam_duck_root),
					(self.pawn_paths.bomb_plant_view, cam_plant_view),
				] {
					extra.push(FieldValue {
						path,
						value: Bits::f32(val),
					});
				}
				extra.push(FieldValue {
					path: self.pawn_paths.anim_graph_enabled,
					value: Bits::bit(!cam_dead),
				});
				let alive = life_state == 0;
				if alive && let Some(pawn) = self.pawns.get(&entry.index) {
					pawn.slots.emit_full_snapshot(&self.pawn_paths.recipe, &mut extra);
				} else if !alive {
					PawnRecipeSlots::emit_full_dead_snapshot(&self.pawn_paths.recipe, &mut extra);
				}
				let raw_handle = if alive { active_weapon_handle } else { None };
				extra.push(FieldValue {
					path: self.pawn_paths.secondary_skeletons,
					value: Bits::varint(u64::from(raw_handle.is_some())),
				});
				if let Some(h) = raw_handle {
					extra.push(FieldValue {
						path: self.pawn_paths.secondary_skeletons_0,
						value: Bits::varint(u64::from(h)),
					});
				}
				extra.push(FieldValue {
					path: self.pawn_paths.ser_context_iter,
					value: Bits::zigzag(ser_context_iter),
				});
				FieldEditor::new(fields).upsert_all(extra);
			} else if let Some(wp) = weapon_paths_for(&mut self.weapon_paths, schema, named, *class_id)? {
				let h_seq_path = wp.h_sequence;
				let seq_start_path = wp.seq_start_time;
				let anim_alg_path = wp.anim_alg;
				let sec_master_path = wp.sec_master_count;
				let deploy_tick_path = wp.deploy_tick;
				fields.retain(|f| f.path != h_seq_path);
				let wpn_opt = self.weapons.get(&entry.index);
				let active = wpn_opt.is_some_and(|w| w.is_active);
				if active {
					fields.retain(|f| f.path != seq_start_path);
				}
				let alg: u32 = if active { 6 } else { 2 };
				let master = i32::from(active);
				let mut editor = FieldEditor::new(fields);
				editor.upsert(anim_alg_path, Bits::varint(u64::from(alg)));
				editor.upsert(sec_master_path, Bits::zigzag(master));
				if active && let Some(dtick) = wpn_opt.and_then(|w| w.deploy_tick) {
					editor.upsert(deploy_tick_path, Bits::varint(u64::from(dtick)));
				}
			}
		}
		Ok(())
	}
}
