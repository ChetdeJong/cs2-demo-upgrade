use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const REFERENCE_14089: &str = "14089_reference";
const MANIFEST_14089: &str = "14089_manifest";
const PHASE2_WEAPONS_14089: &str = "14089_phase2_weapons";
const MESH_GROUPS_14089: &str = "14089_mesh_groups";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reference14089Json {
	patch_version: u32,
	build_num: u32,
	max_classes: u32,
	send_tables: String,
	class_info: String,
}

fn write_u32(out: &mut Vec<u8>, value: u32) {
	out.extend_from_slice(&value.to_le_bytes());
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
	write_u32(out, u32::try_from(bytes.len()).expect("asset slice exceeds u32"));
	out.extend_from_slice(bytes);
}

fn write_str(out: &mut Vec<u8>, value: &str) {
	write_bytes(out, value.as_bytes());
}

fn write_snappy(out_dir: &Path, name: &str, raw: &[u8]) -> Result<()> {
	let compressed = snap::raw::Encoder::new()
		.compress_vec(raw)
		.with_context(|| format!("compress {name}"))?;
	let dest = out_dir.join(format!("{name}.bin"));
	fs::write(&dest, compressed).with_context(|| format!("write {}", dest.display()))
}

fn read_json<T: for<'de> Deserialize<'de>>(data_dir: &Path, name: &str) -> Result<T> {
	let path = data_dir.join(format!("{name}.json"));
	println!("cargo:rerun-if-changed={}", path.display());
	let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
	serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

fn pack_14089_reference(data_dir: &Path, out_dir: &Path, name: &str) -> Result<()> {
	let json: Reference14089Json = read_json(data_dir, name)?;
	let send_tables = BASE64
		.decode(&json.send_tables)
		.with_context(|| format!("decode {name}.json sendTables"))?;
	let class_info = BASE64
		.decode(&json.class_info)
		.with_context(|| format!("decode {name}.json classInfo"))?;

	let mut buf = Vec::with_capacity(20 + send_tables.len() + class_info.len());
	write_u32(&mut buf, json.patch_version);
	write_u32(&mut buf, json.build_num);
	write_u32(&mut buf, json.max_classes);
	write_bytes(&mut buf, &send_tables);
	write_bytes(&mut buf, &class_info);
	write_snappy(out_dir, name, &buf)
}

fn pack_string_list(data_dir: &Path, out_dir: &Path, name: &str) -> Result<()> {
	let items: Vec<String> = read_json(data_dir, name)?;
	let mut buf = Vec::new();
	write_u32(&mut buf, u32::try_from(items.len()).expect("string list exceeds u32"));
	for item in &items {
		write_str(&mut buf, item);
	}
	write_snappy(out_dir, name, &buf)
}

fn pack_mesh_groups(data_dir: &Path, out_dir: &Path, name: &str) -> Result<()> {
	let map: BTreeMap<String, Vec<String>> = read_json(data_dir, name)?;
	let mut buf = Vec::new();
	write_u32(&mut buf, u32::try_from(map.len()).expect("mesh group map exceeds u32"));
	for (model_path, meshes) in &map {
		write_str(&mut buf, model_path);
		write_u32(&mut buf, u32::try_from(meshes.len()).expect("mesh list exceeds u32"));
		for mesh in meshes {
			write_str(&mut buf, mesh);
		}
	}
	write_snappy(out_dir, name, &buf)
}

fn main() -> Result<()> {
	println!("cargo:rerun-if-changed=build.rs");
	let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").context("CARGO_MANIFEST_DIR")?);
	let data_dir = manifest_dir
		.parent()
		.and_then(Path::parent)
		.context("workspace root not found")?
		.join("data");
	let out_dir = PathBuf::from(env::var("OUT_DIR").context("OUT_DIR")?);
	if env::var_os("CARGO_FEATURE_PACK_ASSETS").is_none() {
		return Ok(());
	}

	pack_14089_reference(&data_dir, &out_dir, REFERENCE_14089)?;
	pack_string_list(&data_dir, &out_dir, MANIFEST_14089)?;
	pack_string_list(&data_dir, &out_dir, PHASE2_WEAPONS_14089)?;
	pack_mesh_groups(&data_dir, &out_dir, MESH_GROUPS_14089)?;

	Ok(())
}
