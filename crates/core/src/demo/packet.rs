use crate::demo::{Frame, Stream, cmd, netmsg, pb};
use anyhow::{Context, Result};

pub mod msg {
	// SVC_Messages:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
	pub const SVC_SERVER_INFO: u32 = 40;
	pub const SVC_CREATE_STRING_TABLE: u32 = 44;
	pub const SVC_UPDATE_STRING_TABLE: u32 = 45;
	pub const SVC_PACKET_ENTITIES: u32 = 55;
}

pub mod field {
	// CDemoFileHeader, CDemoPacket, CDemoFullPacket:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/demo.proto
	pub const FILE_HEADER_PATCH_VERSION: u32 = 2;
	pub const PACKET_DATA: u32 = 3;
	pub const FULL_PACKET_STRING_TABLE: u32 = 1;
	pub const FULL_PACKET_PACKET: u32 = 2;

	// CSVCMsg_ServerInfo:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
	pub const SERVER_INFO_PROTOCOL: u32 = 1;
}

pub fn carries_messages(frame_cmd: u32) -> bool {
	matches!(frame_cmd, cmd::PACKET | cmd::SIGNON_PACKET | cmd::FULL_PACKET)
}

pub fn stream(frame_cmd: u32, data: &[u8]) -> Result<&[u8]> {
	let packet = if frame_cmd == cmd::FULL_PACKET {
		match pb::get_bytes(data, field::FULL_PACKET_PACKET)? {
			Some(inner) => inner,
			None => return Ok(&[]),
		}
	} else {
		data
	};
	Ok(pb::get_bytes(packet, field::PACKET_DATA)?.unwrap_or_default())
}

pub fn messages(frame: &Frame<'_>) -> Result<Stream> {
	let data = frame.data()?;
	netmsg::split(stream(frame.cmd, &data)?).with_context(|| frame.describe())
}

fn set_packet_data(packet: &[u8], stream: &[u8]) -> Result<Vec<u8>> {
	let (mut out, replaced) = pb::set_bytes(packet, field::PACKET_DATA, stream)?;
	if replaced == 0 {
		pb::write_bytes_field(&mut out, field::PACKET_DATA, stream);
	}
	Ok(out)
}

pub fn with_stream(frame_cmd: u32, data: &[u8], stream: &[u8]) -> Result<Vec<u8>> {
	if frame_cmd == cmd::FULL_PACKET {
		let inner = pb::get_bytes(data, field::FULL_PACKET_PACKET)?.context("full packet without packet")?;
		let inner = set_packet_data(inner, stream)?;
		Ok(pb::set_bytes(data, field::FULL_PACKET_PACKET, &inner)?.0)
	} else {
		set_packet_data(data, stream)
	}
}
