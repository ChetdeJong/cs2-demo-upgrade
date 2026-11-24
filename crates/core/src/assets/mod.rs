use anyhow::{Context, Result, ensure};

const REF_14089_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/14089_reference.bin"));
const MANIFEST_14089_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/14089_manifest.bin"));
const PHASE2_WEAPONS_14089_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/14089_phase2_weapons.bin"));
const MESH_GROUPS_14089_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/14089_mesh_groups.bin"));

pub struct Reference14089 {
	pub patch_version: u32,
	pub build_num: u32,
	pub max_classes: u32,
	pub send_tables: Vec<u8>,
	pub class_info: Vec<u8>,
}

struct Cursor<'a> {
	data: &'a [u8],
	pos: usize,
}

impl<'a> Cursor<'a> {
	fn new(data: &'a [u8]) -> Self {
		Self { data, pos: 0 }
	}

	fn read_u32(&mut self) -> Result<u32> {
		let bytes = self
			.data
			.get(self.pos..self.pos + 4)
			.context("packed asset truncated")?;
		self.pos += 4;
		Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
	}

	fn read_bytes(&mut self) -> Result<&'a [u8]> {
		let len = self.read_u32()? as usize;
		let bytes = self
			.data
			.get(self.pos..self.pos + len)
			.context("packed asset truncated")?;
		self.pos += len;
		Ok(bytes)
	}

	fn read_str(&mut self) -> Result<String> {
		let bytes = self.read_bytes()?;
		String::from_utf8(bytes.to_vec()).context("packed asset contains invalid UTF-8")
	}

	fn finish(&self) -> Result<()> {
		ensure!(
			self.pos == self.data.len(),
			"packed asset has {} trailing bytes",
			self.data.len() - self.pos
		);
		Ok(())
	}
}

fn decompress(blob: &[u8], label: &str) -> Result<Vec<u8>> {
	snap::raw::Decoder::new()
		.decompress_vec(blob)
		.with_context(|| format!("decompress embedded asset {label}"))
}

pub fn reference_14089() -> Result<Reference14089> {
	let raw = decompress(REF_14089_BLOB, "14089_reference")?;
	let mut cur = Cursor::new(&raw);
	let patch_version = cur.read_u32()?;
	let build_num = cur.read_u32()?;
	let max_classes = cur.read_u32()?;
	let send_tables = cur.read_bytes()?.to_vec();
	let class_info = cur.read_bytes()?.to_vec();
	cur.finish()?;
	Ok(Reference14089 {
		patch_version,
		build_num,
		max_classes,
		send_tables,
		class_info,
	})
}

fn load_string_list(blob: &[u8], label: &str) -> Result<Vec<String>> {
	let raw = decompress(blob, label)?;
	let mut cur = Cursor::new(&raw);
	let count = cur.read_u32()? as usize;
	let mut out = Vec::with_capacity(count);
	for _ in 0..count {
		out.push(cur.read_str()?);
	}
	cur.finish()?;
	Ok(out)
}

pub fn manifest_14089() -> Result<Vec<String>> {
	load_string_list(MANIFEST_14089_BLOB, "14089_manifest")
}

pub fn phase2_weapons_14089() -> Result<Vec<String>> {
	load_string_list(PHASE2_WEAPONS_14089_BLOB, "14089_phase2_weapons")
}

pub fn mesh_groups_14089() -> Result<Vec<(String, Vec<String>)>> {
	let raw = decompress(MESH_GROUPS_14089_BLOB, "14089_mesh_groups")?;
	let mut cur = Cursor::new(&raw);
	let count = cur.read_u32()? as usize;
	let mut out = Vec::with_capacity(count);
	for _ in 0..count {
		let path = cur.read_str()?;
		let mesh_count = cur.read_u32()? as usize;
		let mut meshes = Vec::with_capacity(mesh_count);
		for _ in 0..mesh_count {
			meshes.push(cur.read_str()?);
		}
		out.push((path, meshes));
	}
	cur.finish()?;
	Ok(out)
}
