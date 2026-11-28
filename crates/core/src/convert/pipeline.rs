use crate::codec::Schema;
use crate::convert::Verify;
use crate::convert::port_14089::{self, Port14089};
use crate::convert::port_14130::{self, Port14130};
use crate::convert::port_14155::{self, Port14155};
use crate::convert::progress::{self, Progress};
use crate::convert::schema_map::NamedSchema;
use crate::demo::{self, Demo, DemoWriter, Frame};
use anyhow::{Context, Result, ensure};
use std::borrow::Cow;
use std::io::{Seek, Write};
use std::ops::RangeInclusive;

const SUPPORTED_PATCHES: RangeInclusive<i32> = port_14089::SOURCE_FIRST..=port_14155::SOURCE_LAST;
const TARGET_PATCH: u32 = port_14155::TARGET_PATCH;

#[derive(Debug)]
pub struct UpgradeReport {
	pub patch_from: i32,
	pub patch_to: u32,
	pub bytes_out: u64,
	pub port_14089: Option<port_14089::Report>,
	pub port_14130: Option<port_14130::Report>,
	pub port_14155: port_14155::Report,
}

pub(crate) struct StreamFrame<'a> {
	source: &'a Frame<'a>,
	data: Option<Vec<u8>>,
}

impl<'a> StreamFrame<'a> {
	fn from_source(source: &'a Frame<'a>) -> Self {
		Self { source, data: None }
	}

	pub(crate) fn cmd(&self) -> u32 {
		self.source.cmd
	}

	pub(crate) fn index(&self) -> usize {
		self.source.index
	}

	fn describe(&self) -> String {
		self.source.describe()
	}

	pub(crate) fn data<'b>(&'b self) -> Result<Cow<'b, [u8]>>
	where
		'a: 'b,
	{
		match &self.data {
			Some(bytes) => Ok(Cow::Borrowed(bytes.as_slice())),
			None => self.source.data(),
		}
	}

	pub(crate) fn take_or_decompress(&mut self) -> Result<Vec<u8>> {
		match self.data.take() {
			Some(bytes) => Ok(bytes),
			None => Ok(self.source.data()?.into_owned()),
		}
	}
}

pub(crate) enum StageAction {
	Pass,
	Replace(Vec<u8>),
	Drop,
}

pub(crate) trait Stage {
	fn process(&mut self, frame: &mut StreamFrame<'_>) -> Result<StageAction>;
}

fn apply_stage(stage: &mut impl Stage, sf: &mut StreamFrame<'_>) -> Result<bool> {
	match stage.process(sf).with_context(|| sf.describe())? {
		StageAction::Pass => Ok(true),
		StageAction::Replace(bytes) => {
			sf.data = Some(bytes);
			Ok(true)
		}
		StageAction::Drop => Ok(false),
	}
}

pub fn upgrade<W: Write + Seek>(
	src: &Demo<'_>,
	out: W,
	verify: Verify,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<(W, UpgradeReport)> {
	let patch_from = demo::patch_version(src)?;
	ensure!(
		SUPPORTED_PATCHES.contains(&patch_from),
		"unsupported demo patch {}: supported range is {}..={}",
		demo::format_patch(patch_from),
		demo::format_patch(*SUPPORTED_PATCHES.start()),
		demo::format_patch(*SUPPORTED_PATCHES.end())
	);

	let source_schema = Schema::from_demo(src)?;
	let source_named = NamedSchema::from_schema(&source_schema)?;

	let run_14089 = patch_from <= port_14089::SOURCE_LAST;
	let run_14130 = patch_from <= port_14130::SOURCE_LAST;

	let target_14089 = if run_14089 {
		Some(port_14089::TargetBundle::get()?)
	} else {
		None
	};
	let (downstream_schema, downstream_named) = match target_14089 {
		Some(t) => (&t.schema, &t.named),
		None => (&source_schema, &source_named),
	};

	let mut stage_14089 = match target_14089 {
		Some(t) => Some(Port14089::new(t, &source_schema, &source_named, verify)?),
		None => None,
	};
	let mut stage_14130 = if run_14130 {
		Some(Port14130::new(downstream_schema, downstream_named)?)
	} else {
		None
	};
	let target_14155 = port_14155::TargetBundle::get()?;
	let mut stage_14155 = Port14155::new(target_14155, downstream_schema, downstream_named, src, verify)?;

	let mut writer = DemoWriter::new(out, src.file_info_offset, src.spawn_groups_offset)?;
	let total_frames = src.frames.len();

	for frame in &src.frames {
		progress::emit(on_progress, "upgrade", frame.index, total_frames);
		let mut sf = StreamFrame::from_source(frame);

		if let Some(s) = &mut stage_14089
			&& !apply_stage(s, &mut sf)?
		{
			continue;
		}
		if let Some(s) = &mut stage_14130
			&& !apply_stage(s, &mut sf)?
		{
			continue;
		}
		if !apply_stage(&mut stage_14155, &mut sf)? {
			continue;
		}

		match sf.data {
			Some(payload) => writer.write(
				Some(sf.source),
				sf.source.cmd,
				sf.source.compressed,
				sf.source.tick,
				&payload,
			)?,
			None => writer.copy(sf.source)?,
		}
	}

	progress::emit(on_progress, "upgrade", total_frames, total_frames);
	writer.write_tail(src.tail)?;
	let (out, bytes_out) = writer.finish()?;

	let report_14089 = stage_14089.map(Port14089::finish).transpose()?;
	let report_14130 = stage_14130.map(Port14130::finish).transpose()?;
	let report_14155 = stage_14155.finish()?;

	Ok((
		out,
		UpgradeReport {
			patch_from,
			patch_to: TARGET_PATCH,
			bytes_out,
			port_14089: report_14089,
			port_14130: report_14130,
			port_14155: report_14155,
		},
	))
}
