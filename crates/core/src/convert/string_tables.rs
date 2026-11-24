use crate::demo::packet::msg;
use crate::demo::stringtable::{self, IndexStep, Key, TableFormat};
use crate::demo::{NetMessage, pb};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;

pub const INSTANCE_BASELINE_TABLE: &str = "instancebaseline";

// CSVCMsg_CreateStringTable / CSVCMsg_UpdateStringTable protobuf field tags:
// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
mod create_tag {
	pub const NAME: u32 = 1;
	pub const NUM_ENTRIES: u32 = 2;
	pub const USER_DATA_FIXED_SIZE: u32 = 3;
	pub const USER_DATA_SIZE_BITS: u32 = 5;
	pub const FLAGS: u32 = 6;
	pub const STRING_DATA: u32 = 7;
	pub const UNCOMPRESSED_SIZE: u32 = 8;
	pub const DATA_COMPRESSED: u32 = 9;
	pub const USING_VARINT_BITCOUNTS: u32 = 10;
}

mod update_tag {
	pub const TABLE_ID: u32 = 1;
	pub const NUM_CHANGED_ENTRIES: u32 = 2;
	pub const STRING_DATA: u32 = 3;
}

fn read_i32(bytes: &[u8], tag: u32) -> Result<i32> {
	Ok(pb::get_varint(bytes, tag)?.map_or(0, pb::int32))
}

fn parse_table_format(payload: &[u8]) -> Result<TableFormat> {
	Ok(TableFormat {
		name: pb::get_str(payload, create_tag::NAME)?.unwrap_or_default().to_string(),
		flags: read_i32(payload, create_tag::FLAGS)?,
		fixed_size: read_i32(payload, create_tag::USER_DATA_FIXED_SIZE)? != 0,
		size_bits: read_i32(payload, create_tag::USER_DATA_SIZE_BITS)?,
		varint_bitcounts: read_i32(payload, create_tag::USING_VARINT_BITCOUNTS)? != 0,
	})
}

fn decode_create_data(payload: &[u8]) -> Result<(Vec<u8>, i32, bool)> {
	let compressed = read_i32(payload, create_tag::DATA_COMPRESSED)? != 0;
	let raw = pb::get_bytes(payload, create_tag::STRING_DATA)?.unwrap_or_default();
	let data = if compressed {
		snap::raw::Decoder::new()
			.decompress_vec(raw)
			.context("snappy string table")?
	} else {
		raw.to_vec()
	};
	let count = read_i32(payload, create_tag::NUM_ENTRIES)?;
	Ok((data, count, compressed))
}

pub enum BaselineEvent<'a> {
	Cleared,
	Entry { key: &'a [u8], data: &'a [u8] },
}

// Follows live `instancebaseline` string-table messages without rewriting them.
#[derive(Default)]
pub struct BaselineObserver {
	tables: Vec<TableFormat>,
}

impl BaselineObserver {
	pub fn observe_message(
		&mut self,
		message: &NetMessage,
		mut on_event: impl FnMut(BaselineEvent<'_>) -> Result<()>,
	) -> Result<()> {
		match message.msg_type {
			msg::SVC_CLEAR_ALL_STRING_TABLES => {
				self.tables.clear();
				on_event(BaselineEvent::Cleared)?;
			}
			msg::SVC_CREATE_STRING_TABLE => {
				let format = parse_table_format(&message.payload)?;
				if format.name == INSTANCE_BASELINE_TABLE {
					let (data, count, _) = decode_create_data(&message.payload)?;
					Self::emit_entries(&data, count, &format, &mut on_event)?;
				}
				self.tables.push(format);
			}
			msg::SVC_UPDATE_STRING_TABLE => {
				let table_id = read_i32(&message.payload, update_tag::TABLE_ID)?;
				let format = usize::try_from(table_id)
					.ok()
					.and_then(|id| self.tables.get(id))
					.context("update of unknown string table")?
					.clone();
				if format.name == INSTANCE_BASELINE_TABLE {
					let data = pb::get_bytes(&message.payload, update_tag::STRING_DATA)?.unwrap_or_default();
					let count = read_i32(&message.payload, update_tag::NUM_CHANGED_ENTRIES)?;
					Self::emit_entries(data, count, &format, &mut on_event)?;
				}
			}
			_ => {}
		}
		Ok(())
	}

	fn emit_entries(
		data: &[u8],
		count: i32,
		format: &TableFormat,
		on_event: &mut impl FnMut(BaselineEvent<'_>) -> Result<()>,
	) -> Result<()> {
		let update = stringtable::decode(data, count, format)?;
		for entry in &update.entries {
			let (Some(key), Some(val)) = (&entry.key, &entry.value) else {
				continue;
			};
			let data = val.data()?;
			on_event(BaselineEvent::Entry {
				key: &key.full,
				data: &data,
			})?;
		}
		Ok(())
	}
}

pub enum BaselineDecision {
	Drop,
	Replace { key: Vec<u8>, data: Vec<u8> },
}

// Tracks active string tables and `instancebaseline` index compaction across creates, updates, and clears.
#[derive(Default)]
pub struct BaselineRewriter {
	tables: Vec<TableFormat>,
	removed_slots: BTreeSet<i32>,
}

impl BaselineRewriter {
	pub fn rewrite_message(
		&mut self,
		message: &NetMessage,
		mut transform: impl FnMut(&[u8], &[u8]) -> Result<BaselineDecision>,
	) -> Result<Option<(Vec<u8>, u64)>> {
		match message.msg_type {
			msg::SVC_CLEAR_ALL_STRING_TABLES => {
				self.tables.clear();
				self.removed_slots.clear();
				Ok(None)
			}
			msg::SVC_CREATE_STRING_TABLE => {
				let format = parse_table_format(&message.payload)?;
				self.tables.push(format.clone());
				if format.name != INSTANCE_BASELINE_TABLE {
					return Ok(None);
				}

				let (decoded_bytes, count, compressed) = decode_create_data(&message.payload)?;

				let (stream, kept_count, removed_count) =
					self.rewrite_stream(&decoded_bytes, count, &format, &mut transform)?;
				let stored = if compressed {
					snap::raw::Encoder::new().compress_vec(&stream)?
				} else {
					stream.clone()
				};
				let mut edits = [
					pb::Edit::bytes(create_tag::STRING_DATA, &stored),
					pb::Edit::varint(create_tag::UNCOMPRESSED_SIZE, stream.len() as u64),
					pb::Edit::varint(create_tag::NUM_ENTRIES, kept_count as u64),
				];
				let patched = pb::set_fields(&message.payload, &mut edits)?;
				Ok(Some((patched, removed_count)))
			}
			msg::SVC_UPDATE_STRING_TABLE => {
				let table_id = read_i32(&message.payload, update_tag::TABLE_ID)?;
				let format = usize::try_from(table_id)
					.ok()
					.and_then(|id| self.tables.get(id))
					.context("update of unknown string table")?
					.clone();
				if format.name != INSTANCE_BASELINE_TABLE {
					return Ok(None);
				}

				let data = pb::get_bytes(&message.payload, update_tag::STRING_DATA)?.unwrap_or_default();
				let count = read_i32(&message.payload, update_tag::NUM_CHANGED_ENTRIES)?;
				let (stream, kept_count, removed_count) = self.rewrite_stream(data, count, &format, &mut transform)?;
				let mut edits = [
					pb::Edit::bytes(update_tag::STRING_DATA, &stream),
					pb::Edit::varint(update_tag::NUM_CHANGED_ENTRIES, kept_count as u64),
				];
				let patched = pb::set_fields(&message.payload, &mut edits)?;
				Ok(Some((patched, removed_count)))
			}
			_ => Ok(None),
		}
	}

	fn compacted_index(&self, old_index: i32) -> i32 {
		let dropped_before = self.removed_slots.range(..old_index).count() as i32;
		old_index - dropped_before
	}

	fn rewrite_stream(
		&mut self,
		data: &[u8],
		count: i32,
		format: &TableFormat,
		transform: &mut impl FnMut(&[u8], &[u8]) -> Result<BaselineDecision>,
	) -> Result<(Vec<u8>, i32, u64)> {
		let update = stringtable::decode(data, count, format)?;
		let mut out = stringtable::Update {
			entries: Vec::with_capacity(update.entries.len()),
			pad_bits: 0,
			pad_len: 0,
		};
		let mut prev_index = -1;
		let mut removed_count = 0u64;

		for entry in update.entries {
			ensure!(
				entry.index >= 0,
				"instancebaseline entry has negative index {}",
				entry.index
			);
			let (Some(key), Some(val)) = (&entry.key, &entry.value) else {
				bail!("instancebaseline entry {} missing key or value", entry.index);
			};
			match transform(&key.full, &val.data()?)? {
				BaselineDecision::Drop => {
					self.removed_slots.insert(entry.index);
					removed_count += 1;
				}
				BaselineDecision::Replace {
					key: new_key,
					data: new_data,
				} => {
					self.removed_slots.remove(&entry.index);
					let new_index = self.compacted_index(entry.index);
					let step = IndexStep::between(prev_index, new_index)?;
					prev_index = new_index;
					out.entries.push(stringtable::Entry {
						index: new_index,
						step,
						key: Some(Key::plain(&new_key)),
						value: Some(stringtable::Value::Sized {
							compressed: false,
							bytes: new_data,
						}),
					});
				}
			}
		}

		let kept = out.entries.len() as i32;
		Ok((stringtable::encode(&out, format)?, kept, removed_count))
	}
}

#[derive(Debug, Default)]
struct SnapshotItem {
	key: Option<String>,
	data: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
struct SnapshotTable {
	name: Option<String>,
	items: Vec<SnapshotItem>,
	items_clientside: Vec<SnapshotItem>,
	flags: Option<i32>,
}

// `CDemoStringTables` snapshot codec (used in both `DEM_StringTables` and `DEM_FullPacket`).
#[derive(Debug, Default)]
struct StringTableSnapshot {
	tables: Vec<SnapshotTable>,
}

fn utf8_string(bytes: &[u8]) -> Result<String> {
	String::from_utf8(bytes.to_vec()).context("string table snapshot: invalid UTF-8")
}

impl SnapshotItem {
	fn decode(bytes: &[u8]) -> Result<Self> {
		let mut item = Self::default();
		for field in pb::fields(bytes) {
			let field = field?;
			match (field.number, field.bytes()) {
				(1, Some(key)) => item.key = Some(utf8_string(key)?),
				(2, Some(data)) => item.data = Some(data.to_vec()),
				_ => {}
			}
		}
		Ok(item)
	}

	fn encode(&self, out: &mut Vec<u8>) {
		if let Some(key) = &self.key {
			pb::write_bytes_field(out, 1, key.as_bytes());
		}
		if let Some(data) = &self.data {
			pb::write_bytes_field(out, 2, data);
		}
	}
}

impl StringTableSnapshot {
	fn decode(bytes: &[u8]) -> Result<Self> {
		let mut snap = Self::default();
		for field in pb::fields(bytes) {
			let field = field?;
			let Some(table_bytes) = field.bytes().filter(|_| field.number == 1) else {
				continue;
			};
			let mut table = SnapshotTable::default();
			for tf in pb::fields(table_bytes) {
				let tf = tf?;
				match (tf.number, tf.value) {
					(1, pb::Value::Len(name)) => table.name = Some(utf8_string(name)?),
					(2, pb::Value::Len(item)) => table.items.push(SnapshotItem::decode(item)?),
					(3, pb::Value::Len(item)) => table.items_clientside.push(SnapshotItem::decode(item)?),
					(4, pb::Value::Varint(flags)) => table.flags = Some(pb::int32(flags)),
					_ => {}
				}
			}
			snap.tables.push(table);
		}
		Ok(snap)
	}

	fn encode(&self) -> Vec<u8> {
		let mut out = Vec::new();
		let mut item_buf = Vec::new();
		for table in &self.tables {
			let mut table_buf = Vec::new();
			if let Some(name) = &table.name {
				pb::write_bytes_field(&mut table_buf, 1, name.as_bytes());
			}
			for (field_num, items) in [(2, &table.items), (3, &table.items_clientside)] {
				for item in items {
					item_buf.clear();
					item.encode(&mut item_buf);
					pb::write_bytes_field(&mut table_buf, field_num, &item_buf);
				}
			}
			if let Some(flags) = table.flags {
				pb::write_int32_field(&mut table_buf, 4, flags);
			}
			pb::write_bytes_field(&mut out, 1, &table_buf);
		}
		out
	}
}

pub fn rewrite_baseline_snapshot(
	bytes: &[u8],
	mut transform: impl FnMut(&[u8], &[u8]) -> Result<BaselineDecision>,
) -> Result<(Vec<u8>, u64)> {
	let mut snapshot = StringTableSnapshot::decode(bytes)?;
	ensure!(
		snapshot.encode() == bytes,
		"string table snapshot failed canonical protobuf round-trip"
	);

	let mut removed_count = 0u64;
	for table in snapshot
		.tables
		.iter_mut()
		.filter(|t| t.name.as_deref() == Some(INSTANCE_BASELINE_TABLE))
	{
		for mut item in std::mem::take(&mut table.items) {
			let key = item.key.as_deref().unwrap_or("");
			let data = item.data.as_deref().unwrap_or(&[]);
			match transform(key.as_bytes(), data)? {
				BaselineDecision::Drop => removed_count += 1,
				BaselineDecision::Replace {
					key: new_key,
					data: new_data,
				} => {
					item.key = Some(String::from_utf8(new_key)?);
					item.data = Some(new_data);
					table.items.push(item);
				}
			}
		}
	}

	Ok((snapshot.encode(), removed_count))
}
