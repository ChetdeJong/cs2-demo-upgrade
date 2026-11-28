use crate::codec::{Bits, Command, EntityClasses, Entry, FieldValue, Path, Schema};
use crate::convert::field_ops::{self, FieldEditor};
use crate::convert::port_14089::weapon_anim::WeaponState;
use crate::convert::schema_map::{FastMap, NamedSchema, PAWN_CLASS_NAME};
use crate::demo::{NetMessage, pb};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;

const MODEL_STATE_PREFIX: &str = "m_skeletonInstance.m_modelState";
const BERETTA_BODY_MESHES: u64 = 3;
const BERETTA_HOLSTER_MESH: u64 = 8;

// `GE_FireBullets` (452) field 10 (`sound_type`): pre-14002 silenced shots used 10 instead of 9.
const GE_FIRE_BULLETS: u32 = 452;
const FIRE_BULLETS_SOUND_TYPE_TAG: u32 = 10;
const OLD_SILENCED_SOUND_TYPE: u64 = 10;
const NEW_SILENCED_SOUND_TYPE: u64 = 9;

pub(super) fn patch_silenced_shot(message: &NetMessage) -> Result<Option<Vec<u8>>> {
	if message.msg_type == GE_FIRE_BULLETS
		&& pb::get_varint(&message.payload, FIRE_BULLETS_SOUND_TYPE_TAG)? == Some(OLD_SILENCED_SOUND_TYPE)
	{
		return Ok(Some(
			pb::set_varint(&message.payload, FIRE_BULLETS_SOUND_TYPE_TAG, NEW_SILENCED_SOUND_TYPE)?.0,
		));
	}
	Ok(None)
}

#[derive(Clone, Copy, Default)]
struct ClassFixupPaths {
	weapon_mesh: Option<(Path, Path)>,
	weapon_anim_state: Option<Path>,
	controller_pair: Option<(Path, Path)>,
	ragdoll_pair: Option<(Path, Path)>,
}

// Applies small 14089-native field invariants: weapon body-group choices (incl. Dual Berettas),
// weapon baseline HOLSTERED default, pawn `m_hDefaultController`, and pre-14069 `m_bRagdollClientSide`.
pub(super) struct NativeExtras<'a> {
	target_named: &'a NamedSchema,
	copy_ragdoll_on_entities: bool,
	cache: BTreeMap<u32, ClassFixupPaths>,
}

impl<'a> NativeExtras<'a> {
	pub(super) fn new(source_named: &NamedSchema, target_named: &'a NamedSchema) -> Result<Self> {
		let source_pawn = source_named
			.class_id(PAWN_CLASS_NAME)
			.context("source schema lacks CCSPlayerPawn")?;
		// Only synthesize `m_bRagdollClientSide` when the source schema lacks it (pre-14069).
		let copy_ragdoll_on_entities = source_named.find_path(source_pawn, &["m_bRagdollClientSide"]).is_none();
		Ok(Self {
			target_named,
			copy_ragdoll_on_entities,
			cache: BTreeMap::new(),
		})
	}

	fn paths_for(&mut self, target_class: u32) -> ClassFixupPaths {
		let target_named = self.target_named;
		*self.cache.entry(target_class).or_insert_with(|| {
			let mask_key = format!("{MODEL_STATE_PREFIX}/m_MeshGroupMask");
			let choices_key = format!("{MODEL_STATE_PREFIX}/m_nBodyGroupChoices");
			let weapon_anim_state = target_named.find_path(target_class, &["m_iWeaponGameplayAnimState"]);
			let weapon_mesh = weapon_anim_state.and_then(|_| {
				Some((
					target_named.find_path(target_class, &["CBodyComponent", &mask_key])?,
					target_named.find_path(target_class, &["CBodyComponent", &choices_key])?,
				))
			});
			let controller_pair = target_named
				.find_path(target_class, &["m_hController"])
				.zip(target_named.find_path(target_class, &["m_hDefaultController"]));
			let ragdoll_pair = target_named
				.find_path(target_class, &["m_bClientSideRagdoll"])
				.zip(target_named.find_path(target_class, &["m_bRagdollClientSide"]));
			ClassFixupPaths {
				weapon_mesh,
				weapon_anim_state,
				controller_pair,
				ragdoll_pair,
			}
		})
	}

	pub(super) fn apply_to_entity(&mut self, target_class: u32, fields: &mut Vec<FieldValue>) {
		let paths = self.paths_for(target_class);
		self.apply_common(paths, fields, self.copy_ragdoll_on_entities);
	}

	pub(super) fn apply_to_baseline(&mut self, target_class: u32, fields: &mut Vec<FieldValue>) {
		let paths = self.paths_for(target_class);
		self.apply_common(paths, fields, false);
		// Native 14089 weapon baselines hold a non-zero state; state 0 draws never-equipped weapons in hand.
		if let Some(state_path) = paths.weapon_anim_state {
			FieldEditor::new(fields).upsert(state_path, Bits::varint(u64::from(WeaponState::Holstered.as_u32())));
		}
	}

	fn apply_common(&self, paths: ClassFixupPaths, fields: &mut Vec<FieldValue>, copy_ragdoll: bool) {
		let mut editor = FieldEditor::new(fields);
		if let Some((mask_path, choices_path)) = paths.weapon_mesh
			&& let Some(mask_bits) = editor.find(&mask_path)
		{
			let mask = field_ops::read_resource_id(mask_bits);
			if mask.count_ones() == 2
				&& (mask & BERETTA_HOLSTER_MESH) != 0
				&& (mask & BERETTA_BODY_MESHES).count_ones() == 1
			{
				editor.set_body_group_choices(&choices_path, &[(mask & BERETTA_BODY_MESHES).trailing_zeros(), 0]);
			} else {
				let choice = if mask.count_ones() == 1 {
					mask.trailing_zeros()
				} else {
					0
				};
				editor.set_body_group_choices(&choices_path, &[choice]);
			}
		}
		if let Some((from, to)) = paths.controller_pair {
			editor.copy_if_present(&from, to);
		}
		if copy_ragdoll && let Some((from, to)) = paths.ragdoll_pair {
			editor.copy_if_present(&from, to);
		}
	}
}

// Verifies ported entity entries contain no removed classes and no unmapped plain weapon models.
pub(super) struct OutputVerifier<'a> {
	target_schema: &'a Schema,
	target_named: &'a NamedSchema,
	removed_class_names: &'static [&'static str],
	plain_weapon_models: BTreeMap<u64, u64>,
	is_model_field: FastMap<(u32, Path), bool>,
}

impl<'a> OutputVerifier<'a> {
	pub(super) fn new(
		target_schema: &'a Schema,
		target_named: &'a NamedSchema,
		removed_class_names: &'static [&'static str],
		plain_weapon_models: BTreeMap<u64, u64>,
	) -> Self {
		Self {
			target_schema,
			target_named,
			removed_class_names,
			plain_weapon_models,
			is_model_field: FastMap::default(),
		}
	}

	pub(super) fn verify_entries(&mut self, entries: &[Entry], live_classes: &EntityClasses) -> Result<()> {
		for entry in entries {
			let (class_id, fields) = match &entry.command {
				Command::Create { class_id, fields, .. } => (*class_id, fields),
				Command::Update { fields, .. } => (
					live_classes
						.get(entry.index)
						.with_context(|| format!("update of entity {} which is not live", entry.index))?,
					fields,
				),
				_ => continue,
			};
			let class_name = self.target_schema.class_name(class_id);
			ensure!(
				!self.removed_class_names.contains(&class_name),
				"output still contains removed class {class_name}"
			);
			let target_named = self.target_named;
			for fv in fields {
				let is_model = *self.is_model_field.entry((class_id, fv.path)).or_insert_with(|| {
					target_named
						.describe_path(class_id, &fv.path)
						.ends_with("m_modelState/m_hModel")
				});
				if is_model {
					ensure!(
						!self
							.plain_weapon_models
							.contains_key(&field_ops::read_resource_id(&fv.value)),
						"{} still references a plain weapon model",
						target_named.describe_path(class_id, &fv.path)
					);
				}
			}
		}
		Ok(())
	}
}
