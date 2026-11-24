use crate::demo::{Frame, Stream, cmd, netmsg, pb};
use anyhow::{Context, Result};

pub mod msg {
	// NET_Messages:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/networkbasetypes.proto
	pub const NET_TICK: u32 = 4;
	pub const NET_SPAWN_GROUP_LOAD: u32 = 8;
	pub const NET_SPAWN_GROUP_MANIFEST_UPDATE: u32 = 9;

	// SVC_Messages:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
	pub const SVC_SERVER_INFO: u32 = 40;
	pub const SVC_CREATE_STRING_TABLE: u32 = 44;
	pub const SVC_UPDATE_STRING_TABLE: u32 = 45;
	pub const SVC_PACKET_ENTITIES: u32 = 55;

	// EBaseUserMessages:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/usermessages.proto
	pub const UM_PARTICLE_MANAGER: u32 = 145;

	// EBaseGameEvents:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/gameevents.proto
	pub const GE_SOURCE1_LEGACY_GAME_EVENT_LIST: u32 = 205;
	pub const GE_SOURCE1_LEGACY_GAME_EVENT: u32 = 207;

	// ECstrike15UserMessages:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/cstrike15_usermessages.proto
	pub const CS_UM_WEAPON_MAG_DROP: u32 = 389;
}

pub mod field {
	// CDemoFileHeader, CDemoSpawnGroups, CDemoPacket, CDemoFullPacket:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/demo.proto
	pub const FILE_HEADER_PATCH_VERSION: u32 = 2;
	pub const FILE_HEADER_BUILD_NUM: u32 = 13;
	pub const SPAWN_GROUPS_MSGS: u32 = 3;
	pub const PACKET_DATA: u32 = 3;
	pub const FULL_PACKET_STRING_TABLE: u32 = 1;
	pub const FULL_PACKET_PACKET: u32 = 2;

	// CSVCMsg_ServerInfo:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
	pub const SERVER_INFO_PROTOCOL: u32 = 1;
	pub const SERVER_INFO_MAX_CLASSES: u32 = 11;
	pub const SERVER_INFO_GAME_SESSION_MANIFEST: u32 = 20;

	// CNETMsg_Tick, CNETMsg_SpawnGroup_Load, CNETMsg_SpawnGroup_ManifestUpdate:
	// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/networkbasetypes.proto
	pub const NET_TICK_TICK: u32 = 1;
	pub const SPAWN_GROUP_LOAD_MANIFEST: u32 = 8;
	pub const SPAWN_GROUP_MANIFEST_UPDATE_MANIFEST: u32 = 2;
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

pub fn with_stream(frame_cmd: u32, data: &[u8], stream: &[u8]) -> Result<Vec<u8>> {
	if frame_cmd == cmd::FULL_PACKET {
		let inner = pb::get_bytes(data, field::FULL_PACKET_PACKET)?.context("full packet without packet")?;
		let (inner, _) = pb::set_bytes(inner, field::PACKET_DATA, stream)?;
		Ok(pb::set_bytes(data, field::FULL_PACKET_PACKET, &inner)?.0)
	} else {
		Ok(pb::set_bytes(data, field::PACKET_DATA, stream)?.0)
	}
}
