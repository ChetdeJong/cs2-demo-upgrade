use anyhow::{Context, Result};
use std::collections::HashMap;

const RESOURCE_ID_SEED: u64 = 0xEDAB_CDEF;

// Source 2 resource IDs use MurmurHash64B over the lowercase path without the compiled `_c` suffix.
fn murmur64b(data: &[u8], seed: u64) -> u64 {
	const MULTIPLIER: u32 = 0x5BD1_E995;
	let mix = |hash: u32, word: u32| -> u32 {
		let mut k = word.wrapping_mul(MULTIPLIER);
		k ^= k >> 24;
		k = k.wrapping_mul(MULTIPLIER);
		hash.wrapping_mul(MULTIPLIER) ^ k
	};
	let read_word = |bytes: &[u8]| u32::from_le_bytes(bytes[..4].try_into().unwrap());

	let mut h1 = (seed as u32) ^ data.len() as u32;
	let mut h2 = (seed >> 32) as u32;
	let mut rest = data;

	while rest.len() >= 8 {
		h1 = mix(h1, read_word(rest));
		h2 = mix(h2, read_word(&rest[4..]));
		rest = &rest[8..];
	}
	if rest.len() >= 4 {
		h1 = mix(h1, read_word(rest));
		rest = &rest[4..];
	}
	if !rest.is_empty() {
		for (i, &byte) in rest.iter().enumerate().rev() {
			h2 ^= u32::from(byte) << (8 * i);
		}
		h2 = h2.wrapping_mul(MULTIPLIER);
	}

	h1 ^= h2 >> 18;
	h1 = h1.wrapping_mul(MULTIPLIER);
	h2 ^= h1 >> 22;
	h2 = h2.wrapping_mul(MULTIPLIER);
	h1 ^= h2 >> 17;
	h1 = h1.wrapping_mul(MULTIPLIER);
	h2 ^= h1 >> 19;
	h2 = h2.wrapping_mul(MULTIPLIER);

	(u64::from(h1) << 32) | u64::from(h2)
}

pub fn resource_id(path: &str) -> u64 {
	murmur64b(path.to_ascii_lowercase().as_bytes(), RESOURCE_ID_SEED)
}

// Compiled model mesh groups (`<group>_@<choice>_#&<mesh>`), indexed in order of first appearance.
pub struct BodyGroupLayout {
	group_names: Vec<String>,
	// Bit index `i` in `m_MeshGroupMask` corresponds to `mesh_entries[i] = (group_index, choice_value)`.
	mesh_entries: Vec<(usize, u32)>,
}

impl BodyGroupLayout {
	pub fn parse(model_path: &str, mesh_names: &[String]) -> Result<Self> {
		let mut layout = Self {
			group_names: Vec::new(),
			mesh_entries: Vec::with_capacity(mesh_names.len()),
		};
		for mesh in mesh_names {
			let (group_name, rest) = mesh
				.split_once("_@")
				.with_context(|| format!("{model_path}: invalid mesh group {mesh:?}"))?;
			let choice: u32 = rest
				.split('_')
				.next()
				.unwrap_or("")
				.parse()
				.with_context(|| format!("{model_path}: invalid choice in mesh group {mesh:?}"))?;
			let group_idx = layout.group_index(group_name).unwrap_or_else(|| {
				layout.group_names.push(group_name.to_string());
				layout.group_names.len() - 1
			});
			layout.mesh_entries.push((group_idx, choice));
		}
		Ok(layout)
	}

	pub fn group_count(&self) -> usize {
		self.group_names.len()
	}

	pub fn group_index(&self, name: &str) -> Option<usize> {
		self.group_names.iter().position(|g| g == name)
	}

	pub fn choice_count(&self, group_idx: usize) -> u32 {
		self.mesh_entries.iter().filter(|&&(g, _)| g == group_idx).count() as u32
	}

	pub fn mask_for_choices(&self, choices: &[u32]) -> u64 {
		self.mesh_entries
			.iter()
			.enumerate()
			.filter(|(_, (group_idx, choice))| choices.get(*group_idx) == Some(choice))
			.fold(0u64, |mask, (bit, _)| mask | (1u64 << bit))
	}
}

pub fn load_body_group_map(entries: &[(String, Vec<String>)]) -> Result<HashMap<u64, BodyGroupLayout>> {
	let mut map = HashMap::with_capacity(entries.len());
	for (path, mesh_names) in entries {
		map.insert(resource_id(path), BodyGroupLayout::parse(path, mesh_names)?);
	}
	Ok(map)
}
