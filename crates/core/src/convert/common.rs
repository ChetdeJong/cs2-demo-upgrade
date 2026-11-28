use crate::demo::packet::field;
use crate::demo::{cmd, pb};
use anyhow::{Result, bail, ensure};
use std::sync::OnceLock;

pub(crate) type BaselinePair = (Vec<u8>, Vec<u8>);

pub(crate) fn get_or_init_once<T>(
	cell: &'static OnceLock<Result<T, String>>,
	init: impl FnOnce() -> Result<T>,
) -> Result<&'static T> {
	match cell.get_or_init(|| init().map_err(|e| format!("{e:#}"))) {
		Ok(value) => Ok(value),
		Err(msg) => bail!("{msg}"),
	}
}

pub(crate) fn is_animation_frame(frame_cmd: u32) -> bool {
	matches!(frame_cmd, cmd::ANIMATION_DATA | cmd::ANIMATION_HEADER)
}

pub(crate) fn patch_file_header(data: &[u8], target_patch: u32, build_num: u32) -> Result<Vec<u8>> {
	let (patched, replaced) = pb::set_varint(data, field::FILE_HEADER_PATCH_VERSION, u64::from(target_patch))?;
	ensure!(replaced == 1, "DEM_FileHeader has {replaced} patch_version fields");
	let (patched, _) = pb::set_varint(&patched, field::FILE_HEADER_BUILD_NUM, u64::from(build_num))?;
	ensure!(
		pb::get_varint(&patched, field::FILE_HEADER_PATCH_VERSION)? == Some(u64::from(target_patch)),
		"output header patch_version mismatch"
	);
	Ok(patched)
}

pub(crate) fn patch_server_info(payload: &[u8], target_patch: u32, max_classes: u32) -> Result<Vec<u8>> {
	let (patched, replaced) = pb::set_varint(payload, field::SERVER_INFO_PROTOCOL, u64::from(target_patch))?;
	ensure!(replaced == 1, "svc_ServerInfo has {replaced} protocol fields");
	let (patched, _) = pb::set_varint(&patched, field::SERVER_INFO_MAX_CLASSES, u64::from(max_classes))?;
	Ok(patched)
}
