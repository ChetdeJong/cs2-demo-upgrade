#[cfg(feature = "pack-assets")]
mod check;
#[cfg(feature = "pack-assets")]
mod pawn_fields;
#[cfg(feature = "pack-assets")]
mod port;

use crate::convert::schema_map::{PAWN_CLASS_NAME, SchemaRules};

#[cfg(feature = "pack-assets")]
pub use check::check_output;
#[cfg(feature = "pack-assets")]
pub use port::{Report, run};

pub const SOURCE_FIRST: i32 = 14130;
pub const SOURCE_LAST: i32 = 14141;
pub const TARGET_PATCH: u32 = 14155;

/// Schema changes from 14141 to 14155; also used by extract-ref to derive baseline defaults.
pub const SCHEMA_RULES: SchemaRules = SchemaRules {
	renames: &[
		("CEntityIdentity", "m_nameStringableIndex", "m_nameStringTableIndex"),
		("CLightComponent", "m_nIndirectLight", "m_nBounceLight"),
	],
	moves: &[
		(
			PAWN_CLASS_NAME,
			"m_aimPunchTickBase",
			&["m_pAimPunchServices", "m_predictableBaseTick"],
		),
		(
			PAWN_CLASS_NAME,
			"m_aimPunchTickFraction",
			&["m_pAimPunchServices", "m_predictableBaseTickInterpAmount"],
		),
		(
			PAWN_CLASS_NAME,
			"m_aimPunchAngle",
			&["m_pAimPunchServices", "m_predictableBaseAngle"],
		),
		(
			PAWN_CLASS_NAME,
			"m_aimPunchAngleVel",
			&["m_pAimPunchServices", "m_predictableBaseAngleVel"],
		),
	],
	top_level_copies: &[],
};
